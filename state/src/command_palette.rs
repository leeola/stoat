use crate::{
    app::Stoat,
    cli_spec::CliSpec,
    file_finder::{self, Browse, FileScopes, FinderScope},
    fuzzy,
    host::FsHost,
    input_view::{InputView, SubmitTarget},
    keymap::ActionKeys,
    pane::{FocusTarget, View},
    paths,
    picker::{self, PathPicker, PendingScan, Preview, PreviewPolicy, ScanTarget},
    rebase::RebasePause,
    render::{picker::PlateFit, pixel_rows::RowMetrics},
    run::CmdId,
    user_command::{
        run, ArgKind, CommandArg, CommandSet, Output, PickSpec, RunSpec, TextDefault, UserCommand,
    },
    workspace::Workspace,
};
use ratatui::layout::Rect;
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fmt,
    hash::{Hash, Hasher},
    iter,
    ops::Range,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, OnceLock},
};
use stoat_action::{
    registry, ActionDef, ActionKind, ActionPriority, ParamDef, ParamError, ParamKind, ParamValue,
    ValueSource,
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::{Executor, Task};
use tokio::sync::mpsc::UnboundedReceiver;

pub const DOC_ROWS: u16 = 6;

/// The cell rows of the palette's doc when it lays its lines out by pixels.
///
/// The doc's Island stands 2 px over its first row, as [`PIXEL_DOC_EDGE`]
/// sets it, and 4 px under its last, so 8 rows of 18 px make the board's
/// 150 px island. The box keeps the height of [`DOC_ROWS`], so the list gives
/// the doc its 2 rows.
pub(crate) const PIXEL_DOC_ROWS: u16 = 8;

/// The physical px rows that each pixel History entry on show takes from the
/// top of History's list, with the index of the entry's line in the palette
/// history.
///
/// A press reads it, because pixel rows stand off the cell grid and two
/// entries can share a cell row.
pub(crate) type HistorySpans = Vec<(Range<u32>, usize)>;

pub struct CommandPalette {
    /// The single command-line input, holding the raw text typed after `:`.
    /// Parsed each frame into an optional command plus a trailing argument
    /// by [`CommandPalette::refilter_from_input`].
    pub input: InputView,
    /// The commands matching the current filter text, in display order. The
    /// built-in commands come first, then the user commands, then the `action`
    /// row. Empty while [`Self::command`] is set, since arg mode replaces the
    /// list with the argument picker.
    pub filtered: Vec<PaletteCommand>,
    /// Per-row matched character offsets into each entry's name, parallel to
    /// [`Self::filtered`], used by the renderer to highlight matched cells.
    pub(crate) match_indices: Vec<Vec<u32>>,
    pub selected: usize,
    /// `Some` once the input parses as a known command followed by a space:
    /// the palette is collecting that command's trailing argument inline. The
    /// argument text is the input tail after the command token.
    pub command: Option<PaletteCommand>,
    /// Which parameter of [`Self::command`] the token being typed fills, as
    /// [`arg_index`] counts it in the input tail, or [`user_arg_index`] for a
    /// user command.
    ///
    /// Derived from the same parse as [`Self::command`], so the two change
    /// together, and only when the input does.
    typed_arg: usize,
    /// The command group the input's first token names while no command
    /// parses, such as `git` for `:git `. The list then holds only that
    /// group's commands, and the text after the token narrows them.
    pub(crate) group: Option<&'static str>,
    /// Which subset of actions the palette currently lists. Captured at
    /// open time and toggled by `PaletteScopeToggle` (Shift-Tab).
    pub scope: PaletteScope,
    /// Snapshot of contextual state derived from [`Stoat`] when the palette
    /// opened. Reused across every [`CommandPalette::refilter_from_input`]
    /// call because the workspace cannot mutate while the palette is modal.
    pub availability: Availability,
    /// Rendered filter-list height in rows, refreshed each frame while the
    /// palette lists actions so the half-page handler can size its step.
    /// `None` before the first render, where the step is a single row.
    pub viewport_rows: Option<usize>,
    /// Inline value-picker shown while collecting a picker-sourced argument
    /// (e.g. `:o ` files, `:cd ` directories, `:b ` buffers). `Some` once the
    /// candidate source has been spawned, and held until the palette closes,
    /// where it is disposed. `None` while listing commands or collecting a
    /// free-typed argument.
    pub arg_picker: Option<ArgPicker>,
    /// Content-version stamp for the command-list pool, from the shared
    /// generation counter. Bumped when [`Self::last_filter_key`] shows the
    /// filter inputs changed, so the per-frame version is O(1) instead of a
    /// walk of every filtered command name.
    pub generation: u64,
    /// Hash of the last-refiltered filter inputs (text plus scope). Gates
    /// [`Self::generation`] so it bumps only on a real filter change, not on
    /// every per-frame refilter.
    last_filter_key: u64,
    /// Commands the current scope offers before any query narrows them. The
    /// renderer sizes the modal's list against it and the `action` row.
    ///
    /// Captured from the unfiltered set rather than [`Self::filtered`], so a
    /// typed query leaves the box's size alone under the user typing it. Only
    /// a scope flip changes it.
    pub(crate) offering: usize,
    /// Internal actions the current scope offers, the actions that are no
    /// command, which the header counts as the actions under the `action` row.
    ///
    /// Only a scope flip changes it, as it changes [`Self::offering`].
    pub action_offering: usize,
    /// Whether the input lists the commands or the internal actions, which a
    /// leading `action ` token opens.
    pub namespace: Namespace,
    /// The list columns of the argument picker's plate, measured when the rows
    /// of its list last changed, or `None` before the first measure.
    ///
    /// A change of the tail or of the argument's source refits the plate wider
    /// or narrower, and a selection move keeps it. Each open starts with no
    /// fit.
    ///
    /// See also:
    /// - [`refit_arg_plate`](crate::render::command_palette::refit_arg_plate), which the
    ///   background pump calls to measure it.
    pub(crate) arg_plate_fit: Option<PlateFit>,
    /// The cell and scale that the last frame laid the command list or the
    /// argument list out by, or `None` for a list on whole cell rows.
    ///
    /// The pool that pages a pixel list and the hit test read the layout after
    /// the paint, so the paint keeps its measure here, as it keeps the
    /// picker's `viewport_rows`.
    pub row_metrics: Option<RowMetrics>,
    /// The rows that the Cmd Line took at the box's top in the last frame, 1
    /// before the first.
    ///
    /// An input wider than its row wraps onto more rows, and the body under
    /// them starts lower. The renderer measures the rows as it paints them,
    /// and the hit test and the smooth-scroll emit read the body after the
    /// paint, so they find the rects the frame drew.
    pub header_rows: u16,
    /// The command token at the input's start and its ghost, as the Cmd Line
    /// draws them, or `None` for an input that names no command.
    ///
    /// Each change of the input sets it, so an idle frame walks no registry.
    pub(crate) resolved: Option<ResolvedCommand>,
    /// The keys that run each action from the state the palette opened in,
    /// which the doc region names under the selected command.
    ///
    /// Built one time at open, as
    /// [`keys_by_action`](crate::keymap::Keymap::keys_by_action) builds it, so
    /// a frame walks no keymap.
    pub(crate) keys: ActionKeys,
    /// The lines of the selected entry's doc that the doc island scrolls
    /// past, 0 for a doc that shows from its first line.
    ///
    /// `C-d` and `C-u` move it by [`DOC_SCROLL_STEP`]. A new selection and a
    /// new filter start the doc at its first line again. The paint holds the
    /// scroll where the doc's last line stands on the island's last row, so a
    /// press past the end shows nothing new.
    pub doc_scroll: u16,
    /// The cells of each History entry that the last frame drew, with the
    /// index of the entry's line in the palette history, for the pointer.
    ///
    /// The paint stores it, because a row's height comes from the wrap in the
    /// cells before its age, and the age follows the clock. Empty after a
    /// frame that draws no History or draws it on pixel rows.
    pub history_rows: Vec<(Rect, usize)>,
    /// The spans of the History entries that the last frame drew as pixel
    /// rows, from the top of [`Self::history_body`], for the pointer.
    ///
    /// Empty after a frame that draws History on cell rows or draws none, when
    /// [`Self::history_rows`] maps a press instead.
    pub history_spans: HistorySpans,
    /// The list rect of the last frame's pixel History, which a press reads its
    /// pixel row against, or `None` after a frame with no pixel History.
    pub history_body: Option<Rect>,
    /// The user commands of the config when the palette opened, which a head
    /// names after the built-in commands.
    pub commands: Arc<CommandSet>,
    /// The default that the user command's argument in entry shows after the
    /// typed text while that argument holds no text, or `None`.
    ///
    /// `sync_palette_picker` sets it each frame.
    pub arg_ghost: Option<String>,
    /// The text of each default that the ghost has shown, with the name of its
    /// command and the index of its argument.
    ///
    /// A context value reads the editor and the repository, so it resolves
    /// once for each command and argument while the palette is open.
    pub resolved_defaults: Vec<(String, usize, String)>,
    /// The list of the user command's `pick` argument in entry, or `None`
    /// while no such argument is in entry.
    ///
    /// `sync_palette_picker` starts it when the
    /// argument's entry starts, and drops it for any other input.
    pub pick: Option<PickState>,
    /// The list of the flags or the subcommands of the `cli` command in
    /// entry, with that command's name, or `None` while no such list shows.
    ///
    /// `sync_palette_picker` builds it once the
    /// command's help lands, builds it again when the command or the kind
    /// changes, and drops it for a word that is free text.
    pub cli_list: Option<(String, CliListKind, ArgList)>,
    /// The modal rect that the last paint of a typing stage drew, or `None`
    /// before the first paint.
    ///
    /// The Run Block opens over it, so the plate keeps its top and its width
    /// when Enter runs a Cmd.
    pub plate: Option<Rect>,
    /// The Cmd that the palette shows as its Run Block, or `None` while the
    /// palette takes typing.
    pub block: Option<PaletteBlock>,
}

/// The Cmd that the palette shows as its Run Block, which a `block` command's
/// Enter turns the palette into.
pub struct PaletteBlock {
    pub cmd: CmdId,
    /// The plate of the typing stage when the Run Block opened, whose top row
    /// and width the Run Block keeps.
    pub origin: Rect,
    /// The body rows that the Run Block holds, which grow with the output
    /// while the Cmd runs and take the rows of the finished body at its end.
    pub rows: u16,
}

/// A command that the palette's input names, a registered action or a user
/// command of the config.
#[derive(Clone)]
pub enum PaletteCommand {
    Action(&'static registry::RegistryEntry),
    User(Arc<UserCommand>),
}

impl PaletteCommand {
    /// The name that the palette's list and input spell, the action's command
    /// name or the user command's name.
    pub fn name(&self) -> &str {
        match self {
            PaletteCommand::Action(entry) => &entry.command_name,
            PaletteCommand::User(command) => &command.name,
        }
    }

    /// The parameters of the action, or the arguments of the user command. A
    /// `cli` command takes one, its tail.
    pub fn arg_count(&self) -> usize {
        match self {
            PaletteCommand::Action(entry) => entry.def.params().len(),
            PaletteCommand::User(command) => match command.run {
                RunSpec::Cli { .. } => 1,
                RunSpec::Steps { .. } => command.args.len(),
            },
        }
    }
}

/// A command token that the palette's input names, and the ghost that the Cmd
/// Line draws after it.
///
/// The ghost is the rest of the command's name that the user did not type, so
/// a typed `o` reads as `open`. It is display only: the input, its caret, Tab,
/// and Enter never see it.
pub(crate) struct ResolvedCommand {
    /// The command that the head names, which decides whether the head draws
    /// as a command or as an internal action.
    pub(crate) entry: PaletteCommand,
    /// The typed head's length in chars, from the input's start.
    pub(crate) head_chars: usize,
    /// The text after the head, empty for a head that spells the whole name.
    pub(crate) ghost: String,
}

/// A row of an argument list that the palette builds, as the text it shows
/// and the text it writes.
#[derive(Debug, Clone, PartialEq)]
pub struct ArgRow {
    /// The text that the row shows, which the typed text matches.
    pub label: String,
    /// The text that Tab writes for the row, and Enter for a pick row.
    pub insert: String,
    /// The name of the value that a flag row's flag takes, or `None` for a
    /// row that names no value.
    pub value_name: Option<String>,
    /// The text that a flag or a subcommand row shows after its label, empty
    /// for a pick row.
    pub description: String,
}

/// Which list the argument entry of a `cli` command shows, as
/// [`cli_list_kind`] picks it from the word in entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliListKind {
    /// The tool's own flags, for a word that starts with `-`.
    Flags,
    /// The tool's subcommands, for its first word that is no flag.
    Subcommands,
}

/// The [`ArgRow`]s of an argument list, which the typed text narrows by their
/// labels, and the selection among the rows that match.
#[derive(Default)]
pub struct ArgList {
    pub rows: Vec<ArgRow>,
    /// The indices into [`Self::rows`] of the rows that match the query, best
    /// first.
    pub filtered: Vec<usize>,
    /// The matched char offsets of the leading filtered rows, as
    /// [`picker::rank_into`] stores them. Read them through
    /// [`Self::row_indices`], which covers the rows past its end.
    pub(crate) match_indices: Vec<Vec<u32>>,
    /// The place of the selected row in [`Self::filtered`].
    pub selected: usize,
    /// The rows that the last paint showed, which a page key steps by. `None`
    /// before the first paint.
    pub viewport_rows: Option<usize>,
    /// The parse of the query that [`Self::filtered`] answers, which derives
    /// the offsets of a row past [`Self::match_indices`].
    pattern: Option<fuzzy::Pattern>,
    /// The query that [`Self::filtered`] answers, or `None` while the rows
    /// have no match yet.
    query: Option<String>,
}

impl ArgList {
    /// Replace the rows, ranked against the query of the last
    /// [`Self::refilter`], with the selection on the best row.
    ///
    /// Rows that land from a worker rank at once. The frame that paints them
    /// and the sync of the selected row's preview then see the matches. A list
    /// with no refilter yet shows no match until its first.
    pub fn set_rows(&mut self, rows: Vec<ArgRow>) {
        let query = self.query.take();
        self.rows = rows;
        self.filtered.clear();
        self.match_indices.clear();
        self.selected = 0;
        self.pattern = None;
        if let Some(query) = query {
            self.refilter(&query);
        }
    }

    /// Rank the rows by their labels against `query`, and select the best.
    ///
    /// A query with no atom lists every row in its own order. A query that
    /// the list answers already keeps the matches and the selection, so a
    /// frame that calls this with the same text moves nothing.
    pub fn refilter(&mut self, query: &str) {
        if self.query.as_deref() == Some(query) {
            return;
        }
        let items = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| (index, row.label.as_str()));
        self.pattern = picker::rank_into(
            query,
            items,
            self.rows.len(),
            &mut self.filtered,
            &mut self.match_indices,
        );
        self.selected = 0;
        self.query = Some(query.to_owned());
    }

    /// The selected row, or `None` while no row matches.
    pub fn selected_row(&self) -> Option<&ArgRow> {
        self.rows.get(*self.filtered.get(self.selected)?)
    }

    /// Step the selection by `delta` rows, saturating at both ends.
    pub fn move_selection(&mut self, delta: i32) {
        picker::nav_move(self.filtered.len(), &mut self.selected, delta);
    }

    /// Step the selection by half the rows on show, down for a positive `dir`
    /// and up for a negative one.
    pub fn page(&mut self, dir: i32) {
        self.move_selection(dir * picker::nav_page_step(self.viewport_rows));
    }

    /// The matched char offsets of the label of filtered row `row`.
    ///
    /// See [`picker::row_indices`] for what `scratch` and `matching` are for.
    pub(crate) fn row_indices<'a>(
        &'a self,
        row: usize,
        scratch: &'a mut Vec<u32>,
        matching: &mut fuzzy::Scratch,
    ) -> &'a [u32] {
        let label = self
            .filtered
            .get(row)
            .and_then(|&index| self.rows.get(index))
            .map_or("", |row| row.label.as_str());
        picker::row_indices(
            &self.match_indices,
            self.pattern.as_ref(),
            row,
            label,
            scratch,
            matching,
        )
    }
}

/// The list of a user command's `pick` argument, with the run of its list
/// command that gives the rows.
pub struct PickState {
    /// The name of the command and the index of the argument whose list this
    /// is. A new key starts a new run.
    pub key: (String, usize),
    /// The spec of the argument, whose templates write the rows when the run's
    /// result lands.
    pub spec: Arc<PickSpec>,
    /// The stamp of the run. A result lands only on the list of its own stamp.
    pub generation: u64,
    pub load: PickLoad,
    pub list: ArgList,
    /// The pane that shows the preview of the selected row. Its scratch
    /// editor lives as long as the state, which disposes it when it drops.
    pub preview: Preview,
    /// The shell line of each row's preview, in the order of
    /// [`ArgList::rows`], or no line for a spec with no preview.
    pub preview_lines: Vec<String>,
    /// The text of each preview line that ran, `None` while its run is out.
    ///
    /// A line runs once while the list lives, and a refresh of the list
    /// clears the texts.
    pub previews: HashMap<String, Option<Arc<str>>>,
}

impl PickState {
    /// A state for the list of `spec`, the argument at `key`, whose run of
    /// `generation` is out.
    pub fn new(
        ws: &mut Workspace,
        executor: Executor,
        key: (String, usize),
        spec: Arc<PickSpec>,
        generation: u64,
    ) -> Self {
        Self {
            key,
            spec,
            generation,
            load: PickLoad::Loading,
            list: ArgList::default(),
            preview: Preview::new(ws, executor),
            preview_lines: Vec::new(),
            previews: HashMap::new(),
        }
    }

    /// The preview line of the selected row, or `None` with no row selected or
    /// no preview.
    pub fn selected_preview_line(&self) -> Option<&str> {
        let row = *self.list.filtered.get(self.list.selected)?;
        self.preview_lines.get(row).map(String::as_str)
    }
}

/// Where the run of a pick list's command stands.
#[derive(Debug, Clone, PartialEq)]
pub enum PickLoad {
    /// The command runs, and no row has landed.
    Loading,
    /// The rows have landed.
    Ready,
    /// The command failed. The text is the first line of its stderr that holds
    /// text, or `exit <code>`.
    Failed(String),
}

/// The list that the palette's input names, the commands at the root or the
/// internal actions under the `action` token.
///
/// A command is an action with an alias or a command name of its own, as
/// [`registry::RegistryEntry::is_command`] decides. The internal actions are
/// the lower-level API, so the root keeps them out of the way of the words a
/// user types every day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    Commands,
    Actions,
}

/// The token that opens the internal actions, typed and then a space.
pub const ACTION_TOKEN: &str = "action";

/// The lines that one `C-d` or `C-u` scrolls the doc island, half of its
/// six rows. A press keeps half of the lines that it shows in view.
pub const DOC_SCROLL_STEP: u16 = 3;

/// The def of the palette's `action` row, the one root row that opens the
/// internal actions instead of running an action of its own.
///
/// It lives outside the registry, as the def that [`crate::help`] holds for
/// `SetMode` does. With a def, the list, the pool page, the doc region, Tab,
/// and Enter read the row as any other. Its kind is a placeholder, because
/// nothing dispatches the row.
#[derive(Debug)]
struct ActionRowDef;

impl ActionDef for ActionRowDef {
    fn name(&self) -> &'static str {
        ACTION_TOKEN
    }

    fn kind(&self) -> ActionKind {
        ActionKind::OpenCommandPalette
    }

    fn params(&self) -> &'static [ParamDef] {
        ACTION_ROW_PARAMS
    }

    fn short_desc(&self) -> &'static str {
        "Stoat's internal actions, the lower-level API"
    }

    fn long_desc(&self) -> &'static str {
        "List every action that is no command, the lower-level API that key \
         bindings and config files name. Type an action's name after the \
         token to narrow the list. Type its arguments after the name to run \
         it."
    }
}

static ACTION_ROW_PARAMS: &[ParamDef] = &[
    ParamDef {
        name: "action",
        kind: ParamKind::String,
        value_source: ValueSource::None,
        required: true,
        description: "The internal action to run, by its kebab or its PascalCase name.",
    },
    ParamDef {
        name: "args",
        kind: ParamKind::String,
        value_source: ValueSource::None,
        required: false,
        description: "The action's arguments.",
    },
];

/// The palette's `action` row, which ends the root list and opens the list of
/// the internal actions.
pub(crate) fn action_row() -> &'static registry::RegistryEntry {
    static ROW: OnceLock<registry::RegistryEntry> = OnceLock::new();
    ROW.get_or_init(|| registry::RegistryEntry {
        def: &ActionRowDef,
        create: |_| {
            Err(ParamError::Missing {
                name: "action",
                location: snafu::location!(),
            })
        },
        command_name: ACTION_TOKEN.to_owned(),
    })
}

/// Whether `entry` is the palette's `action` row.
pub(crate) fn is_action_row(entry: &registry::RegistryEntry) -> bool {
    ptr::eq(entry, action_row())
}

/// The inline value-picker the palette shows while collecting an argument
/// whose [`ValueSource`] offers candidates, such as [`ValueSource::Files`] or
/// [`ValueSource::Values`].
///
/// Wraps a shared [`PathPicker`] with the argument's [`ValueSource`], exactly as
/// [`crate::file_finder::FileFinder`] does. The palette parses the command's
/// trailing argument and drives the core's fuzzy list with it, so `:o src/ma`
/// filters the same way the standalone finder does.
pub struct ArgPicker {
    /// What this picker lists, such as workspace files or an argument's
    /// accepted values. Selects the preview policy and whether a streaming
    /// walk feeds the list.
    source: ValueSource,
    /// The shared walk / fuzzy-list / preview core. A file picker leaves its
    /// walk feeding `all_paths`. A buffer picker seeds `all_paths` with the
    /// fixed open-buffer set and has no walk.
    pub core: PathPicker,
    /// Active directory-browse mode for a `/` or `~/` directory argument, or
    /// `None` for the workspace-derived list. Mirrors
    /// [`crate::file_finder::FileFinder`]'s browse: a separate walk rooted at
    /// the typed directory, leaving `core` untouched so backspacing out of the
    /// path restores the workspace list.
    pub browse: Option<Browse>,
    /// The fallback of ignored files under the workspace root, walked by
    /// [`FsHost::walk_all_files_streaming`] for a [`ValueSource::Files`]
    /// argument.
    ///
    /// Installed once [`Self::core`] lists nothing for a tail that names no
    /// explicit path, and kept until the picker is torn down.
    pub ignored: Option<PathPicker>,
    /// The file scope of a [`ValueSource::Files`] argument, or `None` for
    /// every other source.
    ///
    /// It starts at [`FinderScope::All`] at each install, and Shift-Tab steps
    /// it through the cycle of the File Finder. The palette keeps no scope
    /// across opens, so the finder's remembered scope stays its own.
    pub scopes: Option<FileScopes>,
    /// Position within a run of Tab presses, or `None` when the last Tab did
    /// not complete or its result has since been edited. Driven entirely by
    /// [`Self::advance_tab_cycle`].
    cycle: Option<TabCycle>,
}

/// A run of Tab presses walking one query's matches.
///
/// Completing narrows the picker to the completed value, which would leave
/// every later Tab re-completing that same row. Remembering the query the run
/// started from lets each press restore the original match list and step one
/// further into it.
struct TabCycle {
    /// Filter text the run started from. Refiltering against it undoes the
    /// narrowing the previous completion caused.
    query: String,
    /// Row last completed, as an index into `query`'s match list.
    index: usize,
    /// Text last written into the argument tail. A tail that still equals it
    /// means no edit landed between the two presses, which is what makes the
    /// next press a continuation rather than a new run.
    completed: String,
}

impl ArgPicker {
    pub fn new(
        ws: &mut Workspace,
        executor: Executor,
        source: ValueSource,
        git_root: PathBuf,
        walk: Option<(UnboundedReceiver<Vec<PathBuf>>, Task<()>)>,
        all_paths: Vec<PathBuf>,
        scopes: Option<FileScopes>,
    ) -> Self {
        let mut core = PathPicker::new(ws, executor, git_root, walk);
        core.all_paths = all_paths;
        core.picklist.keeps_base_order =
            matches!(source, ValueSource::Branches | ValueSource::Revisions);
        Self {
            source,
            core,
            browse: None,
            ignored: None,
            scopes,
            cycle: None,
        }
    }

    /// The tail a Tab press should complete into the argument, advancing the
    /// Tab cycle over the candidates matching what the user typed.
    ///
    /// The first press completes the highlighted row. Each press after it,
    /// recognized by `tail` still holding the previous press's result, steps to
    /// the next match of the query the run began with and wraps at the end, so
    /// a run of presses walks every candidate. Any edit to the tail in between
    /// ends the run, and the next press starts a fresh one from the edited
    /// text.
    ///
    /// Returns [`None`] when no row is selectable, leaving the input untouched.
    pub fn advance_tab_cycle(&mut self, tail: &str, git_root: &Path) -> Option<String> {
        let resumed = self
            .cycle
            .as_ref()
            .filter(|cycle| cycle.completed == tail)
            .map(|cycle| (cycle.query.clone(), cycle.index));

        let (query, index) = match resumed {
            Some((query, previous)) => {
                // A refilter points the list at the walk, so a scope with a
                // base of its own settles through the scope instead.
                let scoped = self.browse.is_none() && !self.takes_fallback();
                if scoped && let Some(scopes) = &mut self.scopes {
                    scopes.settle(&mut self.core, &query);
                } else {
                    self.active_core().refilter(&query);
                }
                let matches = self.active_core_ref().picklist.filtered.len();
                if matches == 0 {
                    self.cycle = None;
                    return None;
                }
                let index = (previous + 1) % matches;
                self.active_core().picklist.selected = index;
                (query, index)
            },
            None => (tail.to_string(), self.active_core_ref().picklist.selected),
        };

        let Some(selected) = self.selected_path() else {
            self.cycle = None;
            return None;
        };
        let completed =
            chosen_value(self.source, &paths::display_relative(selected, git_root)).to_string();

        self.cycle = Some(TabCycle {
            query,
            index,
            completed: completed.clone(),
        });
        Some(completed)
    }

    /// The picker currently driving the list. Browse mode (a `/` or `~/`
    /// argument) swaps in its own directory-walk picker; every other argument
    /// drives the workspace `core`, or its fallback of ignored files while
    /// [`Self::fallback_active`] holds.
    pub fn active_core(&mut self) -> &mut PathPicker {
        let fallback_active = self.fallback_active();
        match (&mut self.browse, &mut self.ignored) {
            (Some(browse), _) => &mut browse.picker,
            (None, Some(ignored)) if fallback_active => ignored,
            (None, _) => &mut self.core,
        }
    }

    pub fn active_core_ref(&self) -> &PathPicker {
        match (&self.browse, &self.ignored) {
            (Some(browse), _) => &browse.picker,
            (None, Some(ignored)) if self.fallback_active() => ignored,
            (None, _) => &self.core,
        }
    }

    /// Whether the fallback of ignored files stands in for the workspace list.
    pub fn fallback_active(&self) -> bool {
        self.takes_fallback()
            && self.browse.is_none()
            && self.ignored.is_some()
            && self.core.lists_nothing()
    }

    /// The root to walk for a fallback of ignored files, when `tail` needs one
    /// and the picker has none.
    ///
    /// Only a [`ValueSource::Files`] argument falls back, and only once the
    /// workspace list holds nothing for `tail`. A tail that starts with `/` or
    /// `~` names an explicit path, which submit dispatches as typed, so a walk
    /// serves nothing there. A file scope other than [`FinderScope::All`]
    /// takes no fallback, as in the File Finder.
    pub fn wants_ignored_fallback(&self, tail: &str) -> Option<PathBuf> {
        let tail = tail.trim_start();
        let explicit_path = tail.starts_with('/') || tail.starts_with('~');
        if self.source != ValueSource::Files
            || !self.takes_fallback()
            || self.ignored.is_some()
            || explicit_path
            || !self.core.lists_nothing()
        {
            return None;
        }
        Some(self.core.git_root.clone())
    }

    /// Whether the list falls back to ignored files when it lists nothing.
    ///
    /// A picker with no file scope falls back by its source alone. A file
    /// argument falls back only under [`FinderScope::All`], because every
    /// other scope lists a set that the ignored files are no part of.
    fn takes_fallback(&self) -> bool {
        self.scopes
            .as_ref()
            .is_none_or(|scopes| scopes.scope == FinderScope::All)
    }

    /// The picker a scan for `target` reports back to.
    ///
    /// # Panics
    ///
    /// Panics for [`ScanTarget::Fallback`] when no fallback is installed.
    /// [`Self::begin_refilter`] hands out no such scan.
    pub fn scan_target_mut(&mut self, target: ScanTarget) -> &mut PathPicker {
        match (target, &mut self.browse) {
            (ScanTarget::List, Some(browse)) => &mut browse.picker,
            (ScanTarget::List, None) => &mut self.core,
            (ScanTarget::Fallback, _) => self
                .ignored
                .as_mut()
                .expect("a fallback scan has a fallback to land in"),
        }
    }

    /// The argument source this picker was installed for. The palette compares
    /// it against the currently-parsed command's argument source to detect a
    /// stale picker after the command head is edited.
    pub fn source(&self) -> ValueSource {
        self.source
    }

    /// The modified files, whose rows end in the `M` mark, or no file for a
    /// picker with no file scope.
    ///
    /// The list comes from the git-status query of the file scope, so it is
    /// empty until that answer lands.
    pub(crate) fn modified_paths(&self) -> &[PathBuf] {
        self.scopes
            .as_ref()
            .map_or(&[], |scopes| scopes.modified_paths.as_slice())
    }

    /// Absolute path of the currently selected filtered row, if any.
    pub fn selected_path(&self) -> Option<&Path> {
        self.active_core_ref().selected_path()
    }

    /// Absolute path of the selected row while directory-browse mode is active,
    /// or `None` when listing the workspace directories. Submit prefers this
    /// over the typed path so Enter descends into the highlighted directory.
    pub fn browse_selected_path(&self) -> Option<&Path> {
        self.browse.as_ref()?.picker.selected_path()
    }

    /// Adjust the selection cursor by `delta`, saturating at list bounds.
    pub fn move_selection(&mut self, delta: i32) {
        self.active_core().move_selection(delta);
    }

    /// Page the selection cursor by the rendered list height in `dir`.
    pub fn page(&mut self, dir: i32) {
        self.active_core().page(dir);
    }

    fn pump_walk(&mut self) -> bool {
        let pumped = match &mut self.browse {
            Some(browse) => file_finder::pump_capped_walk(&mut browse.picker),
            None => self.core.pump_walk(),
        };
        if let Some(ignored) = &mut self.ignored {
            file_finder::pump_capped_walk(ignored);
        }
        pumped
    }

    /// Prepare the rankings for the active list and its fallback of ignored
    /// files, for a caller that runs them.
    ///
    /// Both lists can hold a whole walk, so the matching goes to a worker like
    /// the finder's. Browse filters its own directory walk against the partial
    /// it holds rather than the typed tail, the directory part having already
    /// gone into the walk's root.
    ///
    /// The fallback ranks the tail only while the list shows no row, or while
    /// its own walk still streams. Otherwise it forgets its results and costs
    /// nothing per keystroke. A file scope refilters the list against its own
    /// base, and a scope other than [`FinderScope::All`] leaves the fallback
    /// alone.
    fn begin_refilter(&mut self, query: &str) -> Vec<PendingScan> {
        let begun = match (&mut self.browse, &mut self.scopes) {
            (Some(browse), _) => {
                browse.picker.pump_scan();
                let partial = browse.partial.clone();
                browse.picker.begin_scan(&partial)
            },
            (None, Some(scopes)) => {
                self.core.pump_scan();
                scopes.pump_modified(&mut self.core);
                scopes.refilter(&mut self.core, query)
            },
            (None, None) => {
                self.core.pump_scan();
                self.core.begin_scan(query)
            },
        };
        let mut pending: Vec<PendingScan> = ScanTarget::List.tag(begun).into_iter().collect();
        if self.takes_fallback()
            && let Some(ignored) = &mut self.ignored
        {
            ignored.pump_scan();
            if !self.core.rows_empty() && !ignored.walking() {
                ignored.forget_results();
            } else {
                pending.extend(ScanTarget::Fallback.tag(ignored.begin_scan(query)));
            }
        }
        pending
    }

    /// Bring the active list and its fallback up to date here and now, for a
    /// caller about to act on the selection rather than paint it.
    ///
    /// The fallback settles only when the list settles to no row, which is
    /// when it stands in for the list. A file scope settles the list against
    /// its own base.
    pub fn settle_scan(&mut self, query: &str) {
        match (&mut self.browse, &mut self.scopes) {
            (Some(browse), _) => {
                let partial = browse.partial.clone();
                browse.picker.settle_scan(&partial);
            },
            (None, Some(scopes)) => scopes.settle(&mut self.core, query),
            (None, None) => self.core.settle_scan(query),
        }
        if self.takes_fallback()
            && self.core.lists_nothing()
            && let Some(ignored) = &mut self.ignored
        {
            ignored.settle_scan(query);
        }
    }

    /// Sync the preview pane per this picker's source. A buffer source previews
    /// the live in-memory buffer, falling back to the disk file when the path
    /// has none. A directory source shows nothing, as do a fixed value set, a
    /// branch list, and a revision list, whose rows name values rather than
    /// readable files. Every other source reads the file from disk.
    fn sync_preview(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
    ) {
        let policy = match self.source {
            ValueSource::Buffers => PreviewPolicy::LiveBufferThenFile,
            ValueSource::Directories => PreviewPolicy::Directory,
            ValueSource::Themes
            | ValueSource::Walkthroughs
            | ValueSource::Branches
            | ValueSource::Revisions
            | ValueSource::Values(_) => PreviewPolicy::NoPreview,
            _ => PreviewPolicy::File,
        };
        self.active_core()
            .sync_preview(ws, fs_host, language_registry, policy);
    }

    /// Leave directory-browse mode, disposing the browse picker's preview so
    /// the registry returns to its pre-browse size. No-op when not browsing.
    pub fn leave_browse(&mut self, ws: &mut Workspace) {
        if let Some(browse) = self.browse.take() {
            browse.picker.dispose(ws);
        }
    }

    /// Tear down the preview editor slots owned by the core, its fallback, and
    /// any active browse picker. Called on every palette-close and
    /// picker-teardown path.
    pub fn dispose(&self, ws: &mut Workspace) {
        self.core.dispose(ws);
        if let Some(ignored) = &self.ignored {
            ignored.dispose(ws);
        }
        if let Some(browse) = &self.browse {
            browse.picker.dispose(ws);
        }
    }
}

/// Palette listing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteScope {
    /// Only actions applicable to the captured [`Availability`] snapshot.
    Active,
    /// Every `palette_visible()` action, regardless of availability.
    All,
    /// The block commands of the config alone, with no built-in command and
    /// no `action` row.
    Config,
    /// The `cli` commands of the config alone, the tools that its
    /// `command NAME = cli(...)` items wrap, with no built-in command and no
    /// `action` row.
    Cli,
}

impl PaletteScope {
    /// The scopes that `S-Tab` steps through, in order.
    ///
    /// [`PaletteScope::Config`] joins the cycle while `commands` holds a block
    /// command, and [`PaletteScope::Cli`] while it holds a `cli` command,
    /// because a scope stays out of the cycle until it lists a row.
    pub(crate) fn cycle(commands: &CommandSet) -> Vec<PaletteScope> {
        let mut scopes = vec![PaletteScope::Active, PaletteScope::All];
        for scope in [PaletteScope::Config, PaletteScope::Cli] {
            if commands.iter().any(|command| scope.lists(command)) {
                scopes.push(scope);
            }
        }
        scopes
    }

    /// Whether the scope lists the user command `command`.
    ///
    /// The Config scope lists the block commands and the Cli scope the `cli`
    /// commands. Every other scope lists each user command.
    fn lists(self, command: &UserCommand) -> bool {
        let cli = matches!(command.run, RunSpec::Cli { .. });
        match self {
            PaletteScope::Active | PaletteScope::All => true,
            PaletteScope::Config => !cli,
            PaletteScope::Cli => cli,
        }
    }

    /// Whether the scope lists the registered actions.
    ///
    /// They are the built-in commands, the `action` row, and the internal
    /// actions under that row. The Config and Cli scopes list user commands
    /// alone.
    pub(crate) fn lists_registry(self) -> bool {
        matches!(self, PaletteScope::Active | PaletteScope::All)
    }

    /// The names of the scopes that `S-Tab` reaches from this one, joined by
    /// ` / `, as the palette's key line names them. The names stand in the
    /// order that the key reaches the scopes in `cycle`.
    pub(crate) fn next_names(self, cycle: &[PaletteScope]) -> String {
        let at = cycle.iter().position(|scope| *scope == self).unwrap_or(0);
        let names: Vec<&str> = cycle
            .iter()
            .cycle()
            .skip(at + 1)
            .take(cycle.len().saturating_sub(1))
            .map(|scope| scope.name())
            .collect();
        names.join(" / ")
    }

    /// The name that the key line gives the scope.
    fn name(self) -> &'static str {
        match self {
            PaletteScope::Active => "applicable",
            PaletteScope::All => "all",
            PaletteScope::Config => "config",
            PaletteScope::Cli => "cli",
        }
    }
}

/// Snapshot of stoat state relevant to per-action availability. Booleans are
/// derived once at palette-open via [`Availability::from_stoat`] so the scope
/// filter is a cheap lookup on every keystroke.
#[derive(Debug, Clone, Copy, Default)]
pub struct Availability {
    /// `workspace.rebase.is_some()`: user has an editable rebase plan.
    pub in_rebase_plan: bool,
    /// `workspace.rebase_active.is_some()`: a rebase is mid-execution
    /// (paused on reword/edit/conflict, or running).
    pub in_rebase_exec: bool,
    /// The in-flight rebase is paused on [`RebasePause::Reword`].
    pub in_rebase_reword: bool,
    /// The in-flight rebase is paused on [`RebasePause::Conflict`].
    pub in_conflict: bool,
    /// The focused pane is an editor showing the side-by-side diff, so the
    /// move-provenance actions have a hunk to resolve against.
    pub diff_view_open: bool,
    /// The focused pane shows a commits list.
    pub commits_open: bool,
    /// The focused pane shows a changes view.
    pub diff_changes_open: bool,
    /// `workspace.review_walk.is_some()`: a commit-by-commit review walk is
    /// running, whether or not one of its diffs is currently open.
    pub review_walk_open: bool,
    /// `workspace.walkthrough.is_some()`: a walkthrough plays, so its stepping
    /// actions have a tour to step.
    pub walkthrough_open: bool,
    /// Focused pane hosts a [`View::Run`].
    pub run_focused: bool,
    /// `workspace.pair_panes().is_some()`: two split panes show two different
    /// files, so the pair diff has its two sides.
    pub pair_open: bool,
    /// `workspace.repo_root.is_some()`: the workspace root sits inside a git
    /// repository, so the git commands have one to act on.
    pub in_repo: bool,
    /// `workspace.merge_state().is_some()`: the last tally read a merge in
    /// progress, so the merge's abort and continue commands have one to end.
    pub in_merge: bool,
}

impl Availability {
    /// Derive the availability snapshot from the active workspace.
    pub fn from_stoat(stoat: &Stoat) -> Self {
        let ws = &stoat.workspaces[stoat.active_workspace];

        let (in_rebase_reword, in_conflict) = ws
            .rebase_active
            .as_ref()
            .and_then(|a| a.pause.as_ref())
            .map(|p| {
                (
                    matches!(p, RebasePause::Reword { .. }),
                    matches!(p, RebasePause::Conflict { .. }),
                )
            })
            .unwrap_or((false, false));

        let focused_view = match ws.focus {
            FocusTarget::SplitPane => Some(ws.panes.pane(ws.panes.focus()).view.clone()),
            FocusTarget::Dock(dock_id) => ws.docks.get(dock_id).map(|d| d.view.clone()),
        };
        let run_focused = matches!(focused_view, Some(View::Run(_)));
        let diff_view_open = match &focused_view {
            Some(View::Editor(id)) => ws.editors.get(*id).is_some_and(|e| e.diff_view),
            _ => false,
        };

        Self {
            in_rebase_plan: ws.rebase.is_some(),
            in_rebase_exec: ws.rebase_active.is_some(),
            in_rebase_reword,
            in_conflict,
            diff_view_open,
            commits_open: ws.focused_commits().is_some(),
            diff_changes_open: ws.focused_diff_changes().is_some(),
            review_walk_open: ws.review_walk.is_some(),
            walkthrough_open: ws.walkthrough.is_some(),
            run_focused,
            pair_open: ws.pair_panes().is_some(),
            in_repo: ws.repo_root.is_some(),
            in_merge: ws.merge_state().is_some(),
        }
    }
}

/// Whether `kind` should appear in the palette's Active scope given `ctx`.
/// All scope bypasses this function entirely. Actions not listed here are
/// always available (globally applicable like `Quit`, `FocusLeft`, etc.).
pub(crate) fn action_is_available(kind: ActionKind, ctx: &Availability) -> bool {
    use ActionKind::*;

    match kind {
        AbortRebase | ExecuteRebase | RebaseNext | RebasePrev | RebaseMoveUp | RebaseMoveDown
        | SetRebaseOpPick | SetRebaseOpSquash | SetRebaseOpFixup | SetRebaseOpDrop
        | SetRebaseOpReword | SetRebaseOpEdit => ctx.in_rebase_plan,

        EnterRebase => ctx.commits_open,

        RebaseContinue | GitRebaseContinue => ctx.in_rebase_exec,
        GitRebaseAbort => ctx.in_rebase_plan || ctx.in_rebase_exec,
        RewordConfirm | RewordAbort => ctx.in_rebase_reword,

        RebaseConflictTakeOurs
        | RebaseConflictTakeTheirs
        | RebaseConflictSkipEntry
        | RebaseConflictNextFile
        | RebaseConflictPrevFile
        | RebaseConflictApply
        | RebaseConflictAbort => ctx.in_conflict,

        JumpToMoveSource
        | JumpToMoveTarget
        | JumpToNextMoveSource
        | JumpToPrevMoveSource
        | QueryMoveRelationships => ctx.diff_view_open,

        DiffPair => ctx.pair_open,

        CloseCommits | CommitsNext | CommitsPrev | CommitsPageDown | CommitsPageUp
        | CommitsFirst | CommitsLast | CommitsRefresh | CommitsOpenReview => ctx.commits_open,

        // DiffChanges is absent on purpose. Like DiffFiles, it opens a screen
        // from anywhere, and on the changes view it flips back to the per-file
        // diff.
        CloseDiffChanges
        | DiffChangesNext
        | DiffChangesPrev
        | DiffChangesPageDown
        | DiffChangesPageUp
        | DiffChangesHalfPageDown
        | DiffChangesHalfPageUp
        | DiffChangesFirst
        | DiffChangesLast
        | DiffChangesOpen
        | DiffChangesExpandUp
        | DiffChangesExpandDown
        | DiffChangesExpandAll
        | DiffChangesCollapse => ctx.diff_changes_open,

        ReviewNextCommit | ReviewPrevCommit | ReviewDone => ctx.review_walk_open,

        GitLs | GitReview | Review | GitCheckout | GitBranch | GitCommit | GitAmend | GitAdd
        | GitRebase | GitStatus | GitDiff | GitDiffCached | GitStash | GitStashPush
        | GitStashPop | GitStashList | GitMerge | ToggleBlame => ctx.in_repo,
        GitMergeAbort | GitMergeContinue => ctx.in_repo && ctx.in_merge,

        // WalkthroughOpen is absent on purpose. A reader opens a tour when none
        // plays, so a gate on one hides it exactly when it is wanted.
        WalkthroughNext
        | WalkthroughPrev
        | WalkthroughNextAnnotation
        | WalkthroughPrevAnnotation
        | WalkthroughForward
        | WalkthroughBackward
        | WalkthroughShowNarration
        | WalkthroughShowDescription
        | WalkthroughDone => ctx.walkthrough_open,

        RunSubmit | RunInterrupt | RunHistoryPrev | RunHistoryNext => ctx.run_focused,

        _ => true,
    }
}

pub enum PaletteOutcome {
    /// Re-render but keep the palette open.
    None,
    /// An action is ready to dispatch, with any inline argument parsed into
    /// its parameter list. The third field is the canonical, re-executable
    /// command line to record in palette history.
    Dispatch(&'static registry::RegistryEntry, Vec<ParamValue>, String),
    /// A user command is ready to run, with one value for each of its
    /// arguments. The third field is the line `<name> <tail>` to record in
    /// palette history.
    Run(Arc<UserCommand>, Vec<String>, String),
}

/// A line of the Run pane prompt whose head names a command, with the values
/// that its arguments parse to, as [`resolve_line`] reads it.
pub enum RunLine {
    /// A registered action, with one value for each parameter that the line
    /// gives.
    Action(&'static registry::RegistryEntry, Vec<ParamValue>),
    /// A user command of the config, with one value for each of its
    /// arguments.
    User(Arc<UserCommand>, Vec<String>),
}

/// Why [`parse_args`] refused the tokens typed for a command with more than one
/// parameter.
#[derive(Debug, PartialEq)]
enum ArgsError {
    /// A token does not parse as its parameter's kind.
    Invalid { param: &'static str, arg: String },
    /// A required parameter has no token.
    Missing { param: &'static str },
    /// A token falls past the last parameter, so no parameter takes it.
    Extra { arg: String },
}

impl fmt::Display for ArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgsError::Invalid { param, arg } => write!(f, "cannot parse `{arg}` as {param}"),
            ArgsError::Missing { param } => write!(f, "{param} is missing"),
            ArgsError::Extra { arg } => write!(f, "no parameter takes `{arg}`"),
        }
    }
}

impl CommandPalette {
    pub fn new(
        ws: &mut Workspace,
        executor: Executor,
        availability: Availability,
        keys: ActionKeys,
        commands: Arc<CommandSet>,
    ) -> Self {
        let input = InputView::create(ws, executor, SubmitTarget::PaletteFilter, "", "insert");
        let scope = PaletteScope::Active;
        let mut filtered = Vec::new();
        let mut match_indices = Vec::new();
        let mut selected = 0;
        refilter(
            "",
            None,
            scope,
            &availability,
            &commands,
            &mut filtered,
            &mut match_indices,
            &mut selected,
        );
        let (offering, action_offering) = scope_offering(scope, &availability, &commands);
        Self {
            input,
            filtered,
            match_indices,
            selected,
            command: None,
            typed_arg: 0,
            group: None,
            scope,
            availability,
            viewport_rows: None,
            arg_picker: None,
            generation: picker::next_generation(),
            last_filter_key: 0,
            offering,
            action_offering,
            namespace: Namespace::Commands,
            arg_plate_fit: None,
            row_metrics: None,
            header_rows: 1,
            resolved: None,
            keys,
            doc_scroll: 0,
            history_rows: Vec::new(),
            history_spans: Vec::new(),
            history_body: None,
            commands,
            arg_ghost: None,
            resolved_defaults: Vec::new(),
            pick: None,
            cli_list: None,
            plate: None,
            block: None,
        }
    }

    /// Rows the modal's list needs for the whole candidate set behind it,
    /// whichever list is showing.
    ///
    /// The command list counts its `action` row with the commands, except under
    /// the Config and Cli scopes, which list no `action` row. The list of the
    /// internal actions keeps the command list's box, so the box holds its
    /// place when `action ` opens that list.
    ///
    /// Arg mode lists the argument picker's candidates, so `:o ` over a large
    /// workspace sizes to the file count rather than the command count. Both
    /// sources are unfiltered bases, so the answer holds while the user types.
    /// A pick list counts its rows, none while its command runs, and so does
    /// the list of a `cli` command.
    pub fn list_rows_hint(&self) -> u16 {
        if let Some(pick) = &self.pick {
            return rows_of(pick.list.rows.len());
        }
        if let Some((_, _, list)) = &self.cli_list {
            return rows_of(list.rows.len());
        }
        match self.arg_picker.as_ref().filter(|_| self.command.is_some()) {
            Some(picker) => rows_of(picker.active_core_ref().picklist.base.len()),
            None => rows_of(self.offering + usize::from(self.scope.lists_registry())),
        }
    }

    /// Rows the modal's doc takes, for the measure that the last frame laid
    /// the list out by.
    ///
    /// The paint, the pool, and the hit test each lay the box out, so each
    /// reads the doc's rows here and all three split the body alike.
    pub fn doc_rows(&self) -> u16 {
        doc_rows(self.row_metrics)
    }

    /// The bytes at the start of each listed command name that the group's
    /// title already shows, the group token and its space, which the rows
    /// leave out. Zero outside a group.
    pub(crate) fn name_offset(&self) -> usize {
        self.group.map_or(0, |group| group.len() + 1)
    }

    /// Step the palette's [`PaletteScope`] to the next one of its cycle, as
    /// [`PaletteScope::cycle`] orders them, and re-run the current-input
    /// filter against the new scope. Called from the `PaletteScopeToggle`
    /// action handler (Shift-Tab).
    pub fn toggle_scope(&mut self, ws: &Workspace) {
        let cycle = PaletteScope::cycle(&self.commands);
        let at = cycle
            .iter()
            .position(|scope| *scope == self.scope)
            .unwrap_or(0);
        self.scope = cycle[(at + 1) % cycle.len()];
        (self.offering, self.action_offering) =
            scope_offering(self.scope, &self.availability, &self.commands);
        self.refilter_from_input(ws);
    }

    /// Returns the palette's [`InputView`]. Used by the focus-resolution path
    /// in `Stoat::focused_editor_ids` so keymap-routed typing hits the correct
    /// scratch buffer.
    pub fn focused_input(&self) -> Option<&InputView> {
        Some(&self.input)
    }

    /// Tear down the editor slots owned by the palette. Called on any palette
    /// close path (`CancelPromptInput`, `Ctrl-C`, or post-`Dispatch` cleanup)
    /// so no input scratch and no preview of an inline picker or a pick list
    /// lingers in the workspace's slotmaps.
    pub fn dispose(&self, ws: &mut Workspace) {
        self.input.dispose(ws);
        if let Some(picker) = &self.arg_picker {
            picker.dispose(ws);
        }
        if let Some(pick) = &self.pick {
            pick.preview.dispose(ws);
        }
    }

    /// Tear down the installed argument picker, disposing its preview editor so
    /// the scratch buffer does not leak. Called when the parsed command's
    /// argument source changes so a fresh picker installs in its place.
    pub fn dispose_arg_picker(&mut self, ws: &mut Workspace) {
        if let Some(picker) = self.arg_picker.take() {
            picker.dispose(ws);
        }
    }

    /// The parameter the argument being typed fills.
    ///
    /// `None` while no command parses, and once the typed tokens run past the
    /// last parameter. A command with one parameter takes the whole tail as its
    /// value, so that parameter answers however many spaces the tail holds.
    pub(crate) fn arg_param(&self) -> Option<&'static ParamDef> {
        match self.command.as_ref()? {
            PaletteCommand::Action(entry) => param_at(entry.def.params(), self.typed_arg),
            PaletteCommand::User(_) => None,
        }
    }

    /// The argument of the user command that the text being typed fills, or
    /// `None` while no user command parses.
    pub(crate) fn user_arg(&self) -> Option<&CommandArg> {
        match self.command.as_ref()? {
            PaletteCommand::User(command) => command.args.get(self.typed_arg),
            PaletteCommand::Action(_) => None,
        }
    }

    /// The default of the user command's argument in entry while that argument
    /// holds no text, with the command's name and the argument's index.
    pub fn empty_default(&self, ws: &Workspace) -> Option<(String, usize, TextDefault)> {
        let (command, index, typed) = self.user_arg_in_entry(ws)?;
        let default = command.args.get(index)?.default()?;
        typed
            .is_empty()
            .then(|| (command.name.clone(), index, default.clone()))
    }

    /// The spec of the user command's `pick` argument in entry, with the
    /// command's name, the argument's index, and the argument's text.
    pub fn pick_in_entry(&self, ws: &Workspace) -> Option<(String, usize, Arc<PickSpec>, String)> {
        let (command, index, typed) = self.user_arg_in_entry(ws)?;
        let ArgKind::Pick(spec) = &command.args.get(index)?.kind else {
            return None;
        };
        Some((command.name.clone(), index, spec.clone(), typed))
    }

    /// The user command that the input names, the index of its argument in
    /// entry, and that argument's text with no whitespace at its ends.
    fn user_arg_in_entry(&self, ws: &Workspace) -> Option<(&Arc<UserCommand>, usize, String)> {
        let PaletteCommand::User(command) = self.command.as_ref()? else {
            return None;
        };
        let text = self.input.text(ws);
        let (_, _, tail) = split_head(&text, &self.availability, &self.commands)?;
        let typed = current_user_arg(tail, command.args.len())
            .1
            .trim()
            .to_owned();
        Some((command, self.typed_arg, typed))
    }

    /// The value source of the argument being typed when it drives an inline
    /// picker ([`ValueSource::Files`], [`ValueSource::Directories`],
    /// [`ValueSource::Buffers`], [`ValueSource::Themes`],
    /// [`ValueSource::Branches`], [`ValueSource::Revisions`], or
    /// [`ValueSource::Values`], e.g. `:o `,
    /// `:cd `, `:b `, `:SetTheme `, `:git log `, or `:auto-reload `), or `None`
    /// otherwise. Gates rendering the picker and routing selection keys to it.
    ///
    /// The argument of a user command picks from the list of its kind, as
    /// [`kind_source`] maps it.
    pub fn arg_source(&self) -> Option<ValueSource> {
        let source = match self.command.as_ref()? {
            PaletteCommand::Action(_) => self.arg_param()?.value_source,
            PaletteCommand::User(_) => kind_source(&self.user_arg()?.kind),
        };
        match source {
            ValueSource::None => None,
            source => Some(source),
        }
    }

    /// The trailing argument text in picker-argument mode, or `None` otherwise.
    /// Drives the inline picker's filter. The tail is everything after the
    /// command's head, as [`split_head`] finds it, so a path argument keeps
    /// its spaces.
    ///
    /// A command with more than one parameter filters on the token being typed
    /// alone, which is empty right after a space. A user command filters on the
    /// text of its argument in entry, as [`current_user_arg`] splits it.
    pub fn arg_tail(&self, ws: &Workspace) -> Option<String> {
        self.arg_source()?;
        let text = self.input.text(ws);
        let (command, _, tail) = split_head(&text, &self.availability, &self.commands)?;
        let tail = match &command {
            PaletteCommand::User(user) => current_user_arg(tail, user.args.len()).1,
            PaletteCommand::Action(_) if command.arg_count() > 1 => split_last_token(tail).1,
            PaletteCommand::Action(_) => tail,
        };
        Some(tail.to_string())
    }

    /// Install the inline picker for `source`. A file picker is fed by an
    /// already-spawned workspace `walk`. A buffer picker is fed by the fixed
    /// `all_paths` set with no walk. `scopes` is the file scope of a file
    /// argument, and `None` for every other source. No-op when a picker
    /// already exists, so the per-frame sync calls this unconditionally on
    /// entering argument mode.
    #[allow(clippy::too_many_arguments)]
    pub fn install_arg_picker(
        &mut self,
        ws: &mut Workspace,
        executor: Executor,
        source: ValueSource,
        git_root: PathBuf,
        walk: Option<(UnboundedReceiver<Vec<PathBuf>>, Task<()>)>,
        all_paths: Vec<PathBuf>,
        scopes: Option<FileScopes>,
    ) {
        if self.arg_picker.is_none() {
            self.arg_picker = Some(ArgPicker::new(
                ws, executor, source, git_root, walk, all_paths, scopes,
            ));
        }
    }

    /// Drive the inline file picker for one frame, draining walk batches,
    /// refiltering against the argument `tail`, and syncing the preview to the
    /// selection. No-op when no picker is installed.
    pub fn sync_arg_picker(
        &mut self,
        tail: &str,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &LanguageRegistry,
    ) -> Vec<PendingScan> {
        let Some(picker) = self.arg_picker.as_mut() else {
            return Vec::new();
        };
        picker.pump_walk();
        let pending = picker.begin_refilter(tail);
        picker.sync_preview(ws, fs_host, language_registry);
        pending
    }

    /// Bring the arg picker's rows up to date with `tail` on this thread.
    ///
    /// For a caller about to read the selection rather than paint it. A scan
    /// running elsewhere answers the tail that started it, and completing or
    /// submitting between keystrokes would otherwise act on the row the
    /// previous tail selected.
    pub fn settle_arg_picker(&mut self, tail: &str) {
        if let Some(picker) = self.arg_picker.as_mut() {
            picker.settle_scan(tail);
        }
    }

    /// Re-parse the input into an optional command and refilter the action
    /// list. `ws` is required to read the [`InputView`]'s current rope
    /// contents. Called every frame by
    /// `sync_palette_picker` before the palette is
    /// painted, so mutations picked up by `handle_insert_key` (typing /
    /// backspace / cursor motion) are reflected without a dedicated sync hook.
    ///
    /// When the input parses as `<command> <arg>` (see [`parse_command`]) the
    /// palette enters arg mode, setting [`Self::command`] and clearing the
    /// action list since the argument picker replaces it. Otherwise the action
    /// list is refiltered against the full text.
    pub fn refilter_from_input(&mut self, ws: &Workspace) {
        let text = self.input.text(ws);

        // The filter output is a pure function of the input text and scope
        // (availability is fixed for the palette's lifetime), so an unchanged
        // key means an identical result. Skip the whole registry walk rather
        // than recompute it every idle frame the palette is open.
        let key = {
            let mut hasher = DefaultHasher::new();
            text.hash(&mut hasher);
            self.scope.hash(&mut hasher);
            hasher.finish()
        };
        if key == self.last_filter_key {
            return;
        }
        self.last_filter_key = key;
        self.generation = picker::next_generation();
        self.doc_scroll = 0;

        self.namespace = match action_query(&text) {
            Some(_) => Namespace::Actions,
            None => Namespace::Commands,
        };
        self.resolved = resolve_typed(&text, self.scope, &self.availability, &self.commands);
        let parsed = parse_command(&text, &self.availability, &self.commands);
        self.typed_arg = parsed.as_ref().map_or(0, |(command, arg)| match command {
            PaletteCommand::Action(_) => arg_index(arg),
            PaletteCommand::User(command) => user_arg_index(arg, command.args.len()),
        });
        self.command = parsed.map(|(command, _)| command);
        self.group = input_group(&text, &self.availability, &self.commands);
        if self.command.is_some() {
            self.filtered.clear();
            self.match_indices.clear();
            self.selected = 0;
        } else {
            refilter(
                &text,
                self.group,
                self.scope,
                &self.availability,
                &self.commands,
                &mut self.filtered,
                &mut self.match_indices,
                &mut self.selected,
            );
        }
    }

    /// Invoke the effective "submit" step for the palette.
    ///
    /// In arg mode (the input parses as `<command> <arg>`) the trailing
    /// argument is parsed into the command's parameters and dispatched. A
    /// command with one parameter takes the whole tail as its value, and one
    /// with more takes a token per parameter through [`parse_args`].
    /// Otherwise the selected action is taken. A zero-arg action dispatches
    /// immediately, while a parameter-taking action rewrites the input to
    /// `"<name> "` to begin inline argument entry. Called from the
    /// `SubmitPromptInput` action handler while the palette is open.
    ///
    /// While the history walks, Enter runs the recalled line as typed. No row
    /// of an argument list stands in for its argument, and the line runs at
    /// any selection. A recalled line that names no command runs nothing,
    /// because History shows no list row to fall back to.
    pub fn handle_submit(&mut self, ws: &mut Workspace) -> PaletteOutcome {
        let walking = ws.palette_history.is_walking();
        let arg_picker = self.arg_picker.as_ref().filter(|_| !walking);
        let text = self.input.text(ws);
        if let Some((command, arg)) = parse_command(&text, &self.availability, &self.commands) {
            let entry = match command {
                PaletteCommand::Action(entry) => entry,
                PaletteCommand::User(command) => return self.submit_user_command(ws, command, arg),
            };
            let params = entry.def.params();
            if params.len() > 1 {
                let picked = param_at(params, arg_index(arg)).and_then(|param| {
                    let picker =
                        arg_picker.filter(|picker| picker.source() == param.value_source)?;
                    let row = picker.selected_path()?.to_string_lossy();
                    Some(chosen_value(param.value_source, &row).to_string())
                });
                return match parse_args(params, arg, picked.as_deref()) {
                    Ok((values, tokens)) => {
                        let line =
                            format!("{} {tokens}", history_head(&PaletteCommand::Action(entry)));
                        PaletteOutcome::Dispatch(entry, values, line)
                    },
                    Err(err) => {
                        tracing::warn!(
                            target: "stoat::command",
                            command = entry.def.name(),
                            ?err,
                            "command arguments rejected"
                        );
                        PaletteOutcome::None
                    },
                };
            }

            let param = &params[0];
            // An explicit `/` or `~` path browses the real filesystem, so a
            // highlighted browse directory wins and Enter descends into it.
            // With no browse selection (a bare `~`, or an empty browse list)
            // the typed path dispatches verbatim rather than being overridden
            // by a fuzzy workspace-directory match.
            let explicit_path = {
                let arg = arg.trim();
                arg.starts_with('/') || arg.starts_with('~')
            };
            let chosen = if explicit_path {
                arg_picker
                    .filter(|picker| picker.source() == param.value_source)
                    .and_then(|picker| picker.browse_selected_path())
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_else(|| arg.to_string())
            } else {
                arg_picker
                    .filter(|picker| picker.source() == param.value_source)
                    .and_then(|picker| picker.selected_path())
                    .map(|path| {
                        chosen_value(param.value_source, &path.to_string_lossy()).to_string()
                    })
                    .unwrap_or_else(|| arg.to_string())
            };
            return match ParamValue::parse(param.kind, &chosen) {
                Ok(value) => {
                    let line = format!(
                        "{} {}",
                        history_head(&PaletteCommand::Action(entry)),
                        chosen
                    );
                    PaletteOutcome::Dispatch(entry, vec![value], line)
                },
                Err(err) => {
                    tracing::warn!(
                        target: "stoat::command",
                        command = entry.def.name(),
                        param = param.name,
                        arg = %chosen,
                        %err,
                        "command argument rejected"
                    );
                    PaletteOutcome::None
                },
            };
        }

        // refilter pins an exact name or alias match to the top slot, so the
        // default selection already sits on that command. This branch is the
        // belt for the frame between a keystroke and the next refilter. While
        // the selection sits at the top slot, an exact name or alias match of
        // the typed text wins, so `w` dispatches SaveBuffer and a name-free
        // alias like `w!` stays reachable. Arrowing to a candidate takes that
        // highlighted entry instead.
        // A conditional token resolves ahead of the alias table so an active
        // context wins, and falls through to it when no context claims the
        // token. Zero-argument commands never reach `parse_command`, so this is
        // where a bare `next` or `done` is resolved. The root resolves only
        // commands, so a bare internal action runs under the `action` token.
        let bare = text.trim();
        if (self.selected == 0 || walking)
            && let Some(command) = resolve_command(bare, &self.availability, &self.commands)
        {
            return self.enter_bare(ws, command);
        }
        if walking {
            tracing::info!(target: "stoat::command", text = %text, "no command matched");
            return PaletteOutcome::None;
        }

        match self.filtered.get(self.selected).cloned() {
            Some(command) => self.enter_bare(ws, command),
            None => {
                tracing::info!(target: "stoat::command", text = %text, "no command matched");
                PaletteOutcome::None
            },
        }
    }

    /// The outcome of Enter on `command` with no argument typed.
    ///
    /// A command that runs with no argument runs. A user command does when
    /// each of its arguments has a default, and it runs with each argument
    /// empty. Any other command opens the entry of its argument, with its name
    /// and a space in the input.
    ///
    /// A `cli` command opens the entry of its tail. While the history walks,
    /// its recalled bare name runs the tool alone, as the run that recorded
    /// the line did.
    fn enter_bare(&mut self, ws: &mut Workspace, command: PaletteCommand) -> PaletteOutcome {
        let runs = match &command {
            PaletteCommand::Action(entry) => dispatches_bare(entry),
            PaletteCommand::User(user) => match user.run {
                RunSpec::Cli { .. } => ws.palette_history.is_walking(),
                RunSpec::Steps { .. } => user.args.iter().all(CommandArg::optional),
            },
        };
        if !runs {
            self.input
                .replace_text(ws, &format!("{} ", typed_head(&command)));
            return PaletteOutcome::None;
        }

        let line = history_head(&command);
        match command {
            PaletteCommand::Action(entry) => PaletteOutcome::Dispatch(entry, Vec::new(), line),
            PaletteCommand::User(user) => {
                let values = vec![String::new(); user.args.len()];
                PaletteOutcome::Run(user, values, line)
            },
        }
    }

    /// The outcome of Enter on the user command `command` with the typed
    /// `tail`.
    ///
    /// The command runs when the tail gives a value to each argument that has
    /// no default, and an argument with a default runs empty. Else the palette
    /// stays open, and the refusal goes to the log as the refusal of a built-in
    /// command does.
    ///
    /// The list of a `file` or `dir` argument in entry gives that argument its
    /// value, as [`Self::picked_user_value`] takes it. The history line holds
    /// the values that are not empty, so a recalled line runs on the picked
    /// path again, and its empty arguments take their defaults again.
    fn submit_user_command(
        &mut self,
        ws: &mut Workspace,
        command: Arc<UserCommand>,
        tail: &str,
    ) -> PaletteOutcome {
        let Some(values) = self.enter_values(ws, &command, tail) else {
            tracing::warn!(
                target: "stoat::command",
                command = %command.name,
                tail = %tail,
                "command arguments rejected"
            );
            return PaletteOutcome::None;
        };

        let line = iter::once(command.name.as_str())
            .chain(values.iter().map(String::as_str))
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        PaletteOutcome::Run(command, values, line)
    }

    /// The values that Enter runs `command` with for the typed `tail`, one for
    /// each argument, or `None` while an argument with no default has none.
    ///
    /// The tail gives the typed values, and the argument list gives the value
    /// of the argument in entry, as [`Self::picked_user_value`] takes it. An
    /// argument with a default stays empty. A `cli` command takes the whole
    /// tail, trimmed, as its one value, which may be empty.
    fn enter_values(
        &mut self,
        ws: &Workspace,
        command: &UserCommand,
        tail: &str,
    ) -> Option<Vec<String>> {
        if let RunSpec::Cli { .. } = command.run {
            return Some(vec![tail.trim().to_owned()]);
        }
        let count = command.args.len();
        let mut values: Vec<String> = split_user_args(tail, count)
            .into_iter()
            .map(str::to_owned)
            .collect();
        if let Some(picked) = self.picked_user_value(ws, command, tail) {
            match values.get_mut(user_arg_index(tail, count)) {
                Some(value) => *value = picked,
                None => values.push(picked),
            }
        }
        if command.args[values.len()..]
            .iter()
            .any(|arg| !arg.optional())
        {
            return None;
        }
        values.resize(count, String::new());
        Some(values)
    }

    /// Whether a submit of the parsed command starts a Cmd that a Run Block
    /// or a Run pane shows, which is true for the built-in `run` and for a
    /// user command under the `block` or the `run_pane` output.
    ///
    /// The key line of an argument stage names `C-Enter` while this holds,
    /// because that key runs such a Cmd as a Job. It reads the output alone,
    /// so a command of action steps under `block` holds it too.
    pub(crate) fn starts_cmd(&self) -> bool {
        match &self.command {
            Some(PaletteCommand::Action(entry)) => entry.def.kind() == ActionKind::Run,
            Some(PaletteCommand::User(user)) => {
                matches!(user.output, Output::Block | Output::RunPane)
            },
            None => false,
        }
    }

    /// The shell line that Enter runs for the input, or `None` for an input
    /// that runs no shell line.
    ///
    /// The key line of a pick list names it. The line reads the values of
    /// [`Self::enter_values`], as the run reads them. A `file` or `dir` value
    /// keeps its leading `~/`, which only the run expands.
    pub(crate) fn enter_line(&mut self, ws: &Workspace) -> Option<String> {
        let PaletteCommand::User(command) = self.command.clone()? else {
            return None;
        };
        let text = self.input.text(ws);
        let (_, _, tail) = split_head(&text, &self.availability, &self.commands)?;
        let values = self.enter_values(ws, &command, tail)?;
        run::run_line_preview(&command, &self.commands, &values)
    }

    /// The value that the argument list gives the argument of `command` that
    /// `tail` puts in entry, or `None` when the typed text stands.
    ///
    /// No list gives a value while the history walks. A `pick` argument takes
    /// the insert of its list's selected row, ranked against the typed text,
    /// and the typed text stands when no row matches. A `file` or `dir`
    /// argument takes a row of its picker. A typed path that starts with `/` or
    /// `~` takes the selected row of its directory browse. Any other text takes
    /// the selected row of the list. The value is the row's path as
    /// [`shell_path`] writes it for the workspace root.
    fn picked_user_value(
        &mut self,
        ws: &Workspace,
        command: &UserCommand,
        tail: &str,
    ) -> Option<String> {
        if ws.palette_history.is_walking() {
            return None;
        }
        let count = command.args.len();
        let index = user_arg_index(tail, count);
        let typed = current_user_arg(tail, count).1.trim();
        let kind = &command.args.get(index)?.kind;
        if let ArgKind::Pick(_) = kind {
            let key = (command.name.clone(), index);
            let pick = self.pick.as_mut().filter(|pick| pick.key == key)?;
            pick.list.refilter(typed);
            return pick.list.selected_row().map(|row| row.insert.clone());
        }

        let source = kind_source(kind);
        let picker = self
            .arg_picker
            .as_ref()
            .filter(|picker| picker.source() == source)?;
        let path = match typed.starts_with('/') || typed.starts_with('~') {
            true => picker.browse_selected_path()?,
            false => picker.selected_path()?,
        };
        Some(shell_path(path, &ws.git_root))
    }
}

/// Bare palette tokens whose meaning depends on application state.
///
/// A conditional command is a short generic word that would be a poor global
/// alias -- `next` is meaningful during a review walk and meaningless outside
/// one -- so instead of claiming the name once, it resolves per invocation
/// against the same [`Availability`] snapshot the Active scope filters by.
///
/// Each token carries an ordered candidate list, so a second context wanting
/// `next` appends its action rather than fighting over the name. The first
/// candidate whose context is active wins. Resolution runs ahead of the static
/// alias table, so an active context beats a 1:1 command name, and falls
/// through to [`registry::lookup_alias`] when no candidate applies.
const CONDITIONAL_COMMANDS: &[(&str, &[ActionKind])] = &[
    (
        "next",
        &[ActionKind::ReviewNextCommit, ActionKind::WalkthroughNext],
    ),
    (
        "prev",
        &[ActionKind::ReviewPrevCommit, ActionKind::WalkthroughPrev],
    ),
    (
        "done",
        &[ActionKind::ReviewDone, ActionKind::WalkthroughDone],
    ),
];

/// Whether `token` is one of the [`CONDITIONAL_COMMANDS`], ASCII case ignored,
/// whatever context is active.
pub(crate) fn is_conditional_token(token: &str) -> bool {
    CONDITIONAL_COMMANDS
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(token))
}

/// Resolve `token` to the first [`CONDITIONAL_COMMANDS`] candidate whose
/// context is active, or `None` when the token is not conditional or no
/// candidate applies.
fn resolve_conditional(
    token: &str,
    ctx: &Availability,
) -> Option<&'static registry::RegistryEntry> {
    let (_, candidates) = CONDITIONAL_COMMANDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(token))?;
    let kind = candidates
        .iter()
        .copied()
        .find(|kind| action_is_available(*kind, ctx))?;
    registry::all().find(|entry| entry.def.kind() == kind)
}

/// Split palette input into a resolved command and its trailing argument text.
///
/// Returns `Some((entry, arg))` only when the text is a command head followed
/// by a space, as [`split_head`] finds it, and the command takes at least one
/// parameter. `arg` is everything after the head, so a path argument keeps its
/// own spaces. Returns `None` for plain filter text, an unknown head, or a
/// zero-argument command, keeping the palette in command-filter mode.
fn parse_command<'a>(
    text: &'a str,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<(PaletteCommand, &'a str)> {
    let (command, _, arg) = split_head(text, ctx, commands)?;
    (command.arg_count() > 0).then_some((command, arg))
}

/// Split palette input into the command its head names, the head, and the text
/// after the space that ends the head.
///
/// A command name such as `git log` holds spaces, so the head is the longest
/// run of leading tokens that names a command, as [`resolve_command`] resolves
/// one. Returns `None` when neither the whole text nor a head that a space
/// ends names a command.
///
/// The whole text is tried first as a command that takes no argument, and it
/// answers with an empty tail. So `review done` ends a review where `review
/// feature` names a revision, and `git rebase continue` never reads as `git
/// rebase` with the argument `continue`.
pub fn split_head<'a>(
    text: &'a str,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<(PaletteCommand, &'a str, &'a str)> {
    if let Some(command) =
        resolve_command(text, ctx, commands).filter(|command| command.arg_count() == 0)
    {
        return Some((command, text, ""));
    }
    text.rmatch_indices(' ').find_map(|(i, _)| {
        let head = &text[..i];
        resolve_command(head, ctx, commands).map(|command| (command, head, &text[i + 1..]))
    })
}

/// The command that the palette head `head` names.
///
/// A built-in command comes first, as [`resolve_head`] resolves one, and then
/// a user command of `commands`. A user command's name holds no space, so no
/// head under the `action` token names one.
pub fn resolve_command(
    head: &str,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<PaletteCommand> {
    resolve_head(head, ctx)
        .map(PaletteCommand::Action)
        .or_else(|| commands.get(head).cloned().map(PaletteCommand::User))
}

/// The entry that the palette head `head` names.
///
/// Under the `action` token the head names an internal action, as
/// [`lookup_action`] finds one. Otherwise it names a command: a conditional
/// command whose context is active first, then a command as [`lookup_root`]
/// finds one.
fn resolve_head(head: &str, ctx: &Availability) -> Option<&'static registry::RegistryEntry> {
    match action_query(head) {
        Some(name) => lookup_action(name),
        None => resolve_conditional(head, ctx).or_else(|| lookup_root(head)),
    }
}

/// The head of a Run pane line, which the prompt resolves by the palette's
/// rule for a head.
///
/// It is the line's first word, or its first two words when the first is the
/// `action` token, because an internal action runs as `action <name>`. The
/// leading whitespace of the line is no part of it. A command name that holds
/// a space, such as `git log`, is no head here, so a line of git runs git.
pub fn line_head(text: &str) -> &str {
    let text = text.trim_start();
    let word_end = |from: usize| {
        text[from..]
            .find(char::is_whitespace)
            .map_or(text.len(), |at| from + at)
    };
    let first = word_end(0);
    if !text[..first].eq_ignore_ascii_case(ACTION_TOKEN) {
        return &text[..first];
    }
    let name = first + (text[first..].len() - text[first..].trim_start().len());
    match name < text.len() {
        true => &text[..word_end(name)],
        false => &text[..first],
    }
}

/// The command that a Run pane line names, with the values that its arguments
/// parse to, or the line of text that says why they do not parse.
///
/// `None` when the line's head, as [`line_head`] takes it, names no command,
/// or names a built-in command that takes no parameter while text follows the
/// head. Such a line runs as a shell line, so `pwd -P` runs the shell's `pwd`.
///
/// A built-in command parses one parameter from the whole rest of the line,
/// as the palette's argument entry does, and more parameters one token each,
/// as [`parse_args`] reads them. A user command takes one value for each
/// argument, as [`split_user_args`] splits the rest, and an empty one for an
/// absent argument. A `cli` command takes the rest as its tail. A required
/// parameter or an argument with no default that gets no value is an error,
/// and so is a value that does not parse. Each error names the head as typed,
/// as a shell names its program.
pub fn resolve_line(
    text: &str,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<Result<RunLine, String>> {
    let head = line_head(text);
    let command = Some(head)
        .filter(|head| !head.is_empty())
        .and_then(|head| resolve_command(head, ctx, commands))?;
    let rest = text.trim_start()[head.len()..].trim();
    let missing = |name: &str| format!("{head}: {name} is missing");

    let user = match command {
        PaletteCommand::Action(entry) => {
            let values = match entry.def.params() {
                [] if !rest.is_empty() => return None,
                [] => Ok(Vec::new()),
                [param] if rest.is_empty() => match param.required {
                    true => Err(missing(param.name)),
                    false => Ok(Vec::new()),
                },
                [param] => ParamValue::parse(param.kind, rest)
                    .map(|value| vec![value])
                    .map_err(|err| format!("{head}: {err}")),
                params => parse_args(params, rest, None)
                    .map(|(values, _)| values)
                    .map_err(|err| format!("{head}: {err}")),
            };
            return Some(values.map(|values| RunLine::Action(entry, values)));
        },
        PaletteCommand::User(user) => user,
    };

    let values = match user.run {
        RunSpec::Cli { .. } => vec![rest.to_owned()],
        RunSpec::Steps { .. } => {
            let count = user.args.len();
            let mut values: Vec<String> = split_user_args(rest, count)
                .into_iter()
                .map(str::to_owned)
                .collect();
            values.resize(count, String::new());
            let absent = user
                .args
                .iter()
                .zip(&values)
                .find(|(arg, value)| value.is_empty() && !arg.optional());
            if let Some((arg, _)) = absent {
                return Some(Err(missing(&arg.name)));
            }
            values
        },
    };
    Some(Ok(RunLine::User(user, values)))
}

/// The text after a leading `action` token and its space, ASCII case ignored,
/// or `None` for a text that lists the commands.
pub fn action_query(text: &str) -> Option<&str> {
    let (token, rest) = text.split_once(' ')?;
    token.eq_ignore_ascii_case(ACTION_TOKEN).then_some(rest)
}

/// The visible command that `token` names, by its exact name, its command
/// name, or an alias, in the order [`registry::lookup_alias`] ranks them.
///
/// Only commands take part, so an internal action's name never hides a
/// command's alias, and a hidden action resolves nowhere in the palette.
fn lookup_root(token: &str) -> Option<&'static registry::RegistryEntry> {
    let command = |entry: &&'static registry::RegistryEntry| {
        entry.is_command() && entry.def.palette_visible()
    };
    registry::lookup(token)
        .filter(command)
        .or_else(|| {
            registry::all()
                .filter(command)
                .find(|entry| entry.command_name.eq_ignore_ascii_case(token))
        })
        .or_else(|| {
            registry::all().filter(command).find(|entry| {
                entry
                    .def
                    .aliases()
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(token))
            })
        })
}

/// The visible internal action that `name` names, by its exact name or its
/// command name, ASCII case ignored.
fn lookup_action(name: &str) -> Option<&'static registry::RegistryEntry> {
    registry::all().find(|entry| {
        !entry.is_command()
            && entry.def.palette_visible()
            && (entry.def.name().eq_ignore_ascii_case(name)
                || entry.command_name.eq_ignore_ascii_case(name))
    })
}

/// The text that names `command` in the palette's input, which Enter and Tab
/// write.
///
/// A command and the `action` row read by their command name, and a user
/// command by its name. An internal action reads as the `action` token and its
/// kebab name, because only that form resolves it.
pub fn typed_head(command: &PaletteCommand) -> String {
    let entry = match command {
        PaletteCommand::Action(entry) => entry,
        PaletteCommand::User(command) => return command.name.clone(),
    };
    match entry.is_command() || is_action_row(entry) {
        true => entry.command_name.clone(),
        false => format!("{ACTION_TOKEN} {}", entry.command_name),
    }
}

/// The command token that palette input `text` names, as the Cmd Line draws
/// it, or `None` when the text names no command.
///
/// At the root the head follows [`named_command`], and the ghost follows
/// [`ghost_of`]. Under the `action` token the head is the token and the
/// action's name when the name resolves. Else the head is the token alone,
/// which names the `action` row. Neither has a ghost.
fn resolve_typed(
    text: &str,
    scope: PaletteScope,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<ResolvedCommand> {
    if let Some(name) = action_query(text) {
        let (entry, head) = split_head(text, ctx, commands)
            .map(|(command, head, _)| (command, head))
            .or_else(|| {
                lookup_action(name.trim_end())
                    .map(|entry| (PaletteCommand::Action(entry), text.trim_end()))
            })
            .unwrap_or((
                PaletteCommand::Action(action_row()),
                &text[..ACTION_TOKEN.len()],
            ));
        return Some(ResolvedCommand {
            entry,
            head_chars: head.chars().count(),
            ghost: String::new(),
        });
    }

    let (entry, head) = named_command(text, scope, ctx, commands)?;
    let ghost = match &entry {
        PaletteCommand::Action(action) => ghost_of(head, &action.command_name),
        PaletteCommand::User(user) => ghost_of(head, &user.name),
    };
    Some(ResolvedCommand {
        entry,
        head_chars: head.chars().count(),
        ghost,
    })
}

/// The command that the typed head of palette input `text` names at the root,
/// and the head, or `None` when no head names a command.
///
/// A head that [`split_head`] finds names its command first. Else the whole
/// text less its trailing whitespace names a command, as [`resolve_command`]
/// resolves one. Else a text with no whitespace names the one command that
/// `scope` offers whose name starts with it, ASCII case ignored. The user
/// commands that `scope` lists take part, and in a scope that lists the
/// registry the `action` row takes part as one more command. So `quit-al`
/// names `quit-all`, `act` names the `action` row, and `wri` names none of the
/// commands that start with it.
fn named_command<'a>(
    text: &'a str,
    scope: PaletteScope,
    ctx: &Availability,
    commands: &CommandSet,
) -> Option<(PaletteCommand, &'a str)> {
    if let Some((command, head, _)) = split_head(text, ctx, commands) {
        return Some((command, head));
    }

    let whole = text.trim_end();
    if let Some(command) = resolve_command(whole, ctx, commands) {
        return Some((command, whole));
    }

    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    let starts = |command: &PaletteCommand| {
        command
            .name()
            .get(..text.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(text))
    };
    let mut named = registry::all()
        .filter(|entry| entry.is_command() && offers(entry, scope, ctx))
        .chain(iter::once(action_row()).filter(|_| scope.lists_registry()))
        .map(PaletteCommand::Action)
        .chain(
            commands
                .iter()
                .filter(|command| scope.lists(command))
                .cloned()
                .map(PaletteCommand::User),
        )
        .filter(starts);
    match (named.next(), named.next()) {
        (Some(command), None) => Some((command, text)),
        _ => None,
    }
}

/// The ghost that the Cmd Line draws after `head`, the typed head of the
/// command named `name`.
///
/// A head that starts the name, ASCII case ignored, has the rest of the name,
/// so `o` gives `pen`, and a head that spells the whole name has no ghost. Any
/// other head is an alias with no rest to show, so its ghost is a space,
/// U+00B7, a space, and the whole name.
fn ghost_of(head: &str, name: &str) -> String {
    match name.get(..head.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(head) => name[head.len()..].to_owned(),
        _ => format!(" \u{b7} {name}"),
    }
}

/// The values that a user command with `count` arguments takes from the typed
/// `tail`, each trimmed.
///
/// One argument takes the whole tail. With two or more, each argument but the
/// last takes one word, and the last takes the rest, so a message keeps its
/// spaces. No value is empty, so a tail with too few words gives fewer than
/// `count` values.
pub(crate) fn split_user_args(tail: &str, count: usize) -> Vec<&str> {
    let mut values = Vec::with_capacity(count);
    let mut rest = tail.trim();
    while values.len() + 1 < count && !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        values.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    if count > 0 && !rest.is_empty() {
        values.push(rest);
    }
    values
}

/// Which argument of a user command with `count` arguments the text at the
/// end of `tail` fills, counting from zero.
///
/// The last argument takes the rest of the tail, so the count stops there.
fn user_arg_index(tail: &str, count: usize) -> usize {
    arg_index(tail).min(count.saturating_sub(1))
}

/// `tail` split before the argument that it puts in entry, for a user command
/// with `count` arguments. The parts are the text kept ahead of that argument
/// and the argument's own text.
///
/// An argument before the last is one word, and the last takes the rest of
/// the tail, as [`split_user_args`] reads them. The kept text holds its
/// whitespace byte for byte, so a completion written after it keeps the
/// spacing that the user typed.
pub fn current_user_arg(tail: &str, count: usize) -> (&str, &str) {
    let mut start = tail.len() - tail.trim_start().len();
    for _ in 0..user_arg_index(tail, count) {
        let word = tail[start..]
            .find(char::is_whitespace)
            .map_or(tail.len(), |end| start + end);
        start = tail.len() - tail[word..].trim_start().len();
    }
    tail.split_at(start)
}

/// `path` as a value of a user command's shell step, which runs in the
/// workspace root `root`. A path under the root is relative to it, and any
/// other path stays whole.
pub(crate) fn shell_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// The value source of the list that a user command's argument of kind `kind`
/// picks from. A `text` argument picks from no list, and a `pick` argument
/// from the palette's own [`PickState`] list.
fn kind_source(kind: &ArgKind) -> ValueSource {
    match kind {
        ArgKind::Text { .. } | ArgKind::Pick(_) => ValueSource::None,
        ArgKind::File => ValueSource::Files,
        ArgKind::Dir => ValueSource::Directories,
    }
}

/// Which parameter the token being typed at the end of `tail` fills, counting
/// from zero.
///
/// A space ends a token, so a tail that ends in whitespace starts the next
/// parameter before its first character arrives.
fn arg_index(tail: &str) -> usize {
    let tokens = tail.split_whitespace().count();
    if tail.ends_with(char::is_whitespace) {
        tokens
    } else {
        tokens.saturating_sub(1)
    }
}

/// The list that the argument entry of a `cli` command whose help gives
/// `spec` shows for the typed `tail`, or `None` while the word in entry is
/// free text.
///
/// The word in entry is the tail's last word, as [`split_last_token`] splits
/// it. A word that starts with `-` lists the flags, and the first word that is
/// no flag lists the subcommands. Each list shows only while the spec holds
/// rows for it, so a tool with an empty spec shows no list.
pub fn cli_list_kind(spec: &CliSpec, tail: &str) -> Option<CliListKind> {
    let (kept, word) = split_last_token(tail);
    if word.starts_with('-') {
        return (!spec.flags.is_empty()).then_some(CliListKind::Flags);
    }
    let first = kept.split_whitespace().all(|kept| kept.starts_with('-'));
    (first && !spec.subcommands.is_empty()).then_some(CliListKind::Subcommands)
}

/// `tail` split before the token being typed, as the text kept ahead of it and
/// the token itself.
///
/// The token is empty when `tail` ends in whitespace. The kept text holds its
/// whitespace byte for byte, so a completion written after it keeps the
/// spacing the user typed.
pub fn split_last_token(tail: &str) -> (&str, &str) {
    let start = tail.trim_end_matches(|c: char| !c.is_whitespace()).len();
    tail.split_at(start)
}

/// The parameter of `params` that the argument at `index` fills.
///
/// A lone parameter takes the whole tail, spaces and all, so it answers every
/// index. `None` past the last of several.
fn param_at(params: &'static [ParamDef], index: usize) -> Option<&'static ParamDef> {
    match params {
        [only] => Some(only),
        _ => params.get(index),
    }
}

/// The values a command with more than one parameter takes from `tail`, and
/// the tokens as one space-separated line for palette history.
///
/// Each whitespace-separated token fills the next parameter in order.
/// `picked` is the highlighted row of the picker for the token being typed.
/// It stands in for that token, or follows the tokens when `tail` ends in
/// whitespace, so Enter takes the row as it does for a lone parameter.
fn parse_args(
    params: &'static [ParamDef],
    tail: &str,
    picked: Option<&str>,
) -> Result<(Vec<ParamValue>, String), ArgsError> {
    let mut tokens: Vec<&str> = tail.split_whitespace().collect();
    if let Some(picked) = picked {
        match tokens.get_mut(arg_index(tail)) {
            Some(token) => *token = picked,
            None => tokens.push(picked),
        }
    }
    if let Some(extra) = tokens.get(params.len()) {
        return Err(ArgsError::Extra {
            arg: extra.to_string(),
        });
    }

    let mut values = Vec::with_capacity(tokens.len());
    for (param, token) in params.iter().zip(&tokens) {
        let value = ParamValue::parse(param.kind, token).map_err(|_| ArgsError::Invalid {
            param: param.name,
            arg: token.to_string(),
        })?;
        values.push(value);
    }
    if let Some(param) = params[tokens.len()..].iter().find(|param| param.required) {
        return Err(ArgsError::Missing { param: param.name });
    }

    Ok((values, tokens.join(" ")))
}

/// The command group the palette lists for `text`, which the text's first token
/// names while the text parses as no command.
///
/// The list under the `action` token holds no group, so a text there answers
/// `None`.
pub fn input_group(text: &str, ctx: &Availability, commands: &CommandSet) -> Option<&'static str> {
    if action_query(text).is_some() || parse_command(text, ctx, commands).is_some() {
        return None;
    }
    let (token, _) = text.split_once(' ')?;
    registry::group_of(token)
}

/// Whether submitting `entry`'s bare name runs it, rather than opening argument
/// entry.
///
/// True for a command taking no arguments, and for one whose first argument is
/// optional. The latter would otherwise be unreachable in its no-argument form,
/// since the palette rewrites the input to `"<name> "` and waits for a value
/// that the command does not require.
fn dispatches_bare(entry: &registry::RegistryEntry) -> bool {
    entry
        .def
        .params()
        .first()
        .is_none_or(|param| !param.required)
}

/// The head to record for `command` in palette history, its first alias when it
/// has one, else its [`typed_head`]. A user command records its name.
///
/// Each re-resolves through [`parse_command`], so a recalled `head [arg]` line
/// runs again. A command without an alias records its command name. An
/// internal action records the `action` token and its kebab name, because the
/// root resolves no internal action. The alias is preferred because it reads
/// like the short form a user types (`cd`, not `set-cwd`).
pub fn history_head(command: &PaletteCommand) -> String {
    let alias = match command {
        PaletteCommand::Action(entry) => entry.def.aliases().first(),
        PaletteCommand::User(_) => None,
    };
    match alias {
        Some(alias) => (*alias).to_owned(),
        None => typed_head(command),
    }
}

/// `line`, a palette history line from a saved state, in the form that the
/// palette runs.
///
/// A line whose first word names an internal action and no command gains the
/// `action` token. The root resolves no internal action, so a saved line that
/// names one bare runs nothing. Any other line stays as it is.
pub(crate) fn migrate_history_line(line: String) -> String {
    let first = line.split_whitespace().next().unwrap_or("");
    match lookup_action(first).is_some() && lookup_root(first).is_none() {
        true => format!("{ACTION_TOKEN} {line}"),
        false => line,
    }
}

/// The value a picker row under `source` stands for.
///
/// A [`ValueSource::Revisions`] row names a branch, or a commit as its short
/// sha and summary. The argument takes the revision alone, so the row is cut
/// at its first space. Every other source's row is its value whole, which
/// keeps a path with spaces in one piece.
fn chosen_value(source: ValueSource, row: &str) -> &str {
    match source {
        ValueSource::Revisions => row.split_once(' ').map_or(row, |(value, _)| value),
        _ => row,
    }
}

/// Whether `entry` belongs in the palette's list under `scope`.
///
/// The Active scope hides the actions that do not apply to the current
/// workspace state. So a scope flip changes how many commands the palette
/// offers, not just their order. The Config and Cli scopes offer no registered
/// action, as [`PaletteScope::lists_registry`] says.
fn offers(
    entry: &registry::RegistryEntry,
    scope: PaletteScope,
    availability: &Availability,
) -> bool {
    scope.lists_registry()
        && entry.def.palette_visible()
        && (scope != PaletteScope::Active || action_is_available(entry.def.kind(), availability))
}

/// How many commands and how many internal actions `scope` offers before any
/// query narrows them. The commands count the user commands of `commands`
/// that `scope` lists.
fn scope_offering(
    scope: PaletteScope,
    availability: &Availability,
    commands: &CommandSet,
) -> (usize, usize) {
    let users = commands
        .iter()
        .filter(|command| scope.lists(command))
        .count();
    registry::all()
        .filter(|entry| offers(entry, scope, availability))
        .fold((users, 0), |(commands, actions), entry| {
            match entry.is_command() {
                true => (commands + 1, actions),
                false => (commands, actions + 1),
            }
        })
}

/// A candidate count as list rows, saturating past what any screen could show.
fn rows_of(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

/// Rank the entries that palette input `input` lists under `scope` into
/// `filtered` and `match_indices`, and clamp `selected` to the result.
///
/// At the root the list holds the commands, the user commands of `commands`
/// that `scope` lists among them. With a query they rank with the built-in
/// commands by name, and with none they follow the built-in commands in
/// declaration order. Under `group` only the group's commands appear, and the
/// text after the group token narrows them.
///
/// With no group the `action` row ends the list when the query holds no atom
/// or matches the row's name. The row leads the list when the query is the
/// word `action`. The Config and Cli scopes list no `action` row. Under the
/// `action` token the list holds the internal actions, which the text after
/// the token narrows by their kebab names. Each match position indexes the
/// whole command name either way. Neither a group nor the `action` list holds
/// a user command.
#[allow(clippy::too_many_arguments)]
pub(crate) fn refilter(
    input: &str,
    group: Option<&str>,
    scope: PaletteScope,
    availability: &Availability,
    commands: &CommandSet,
    filtered: &mut Vec<PaletteCommand>,
    match_indices: &mut Vec<Vec<u32>>,
    selected: &mut usize,
) {
    let actions = action_query(input);
    let users: Vec<Arc<UserCommand>> = match (actions, group) {
        (None, None) => commands
            .iter()
            .filter(|command| scope.lists(command))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let visible: Vec<&'static registry::RegistryEntry> = registry::all()
        .filter(|entry| offers(entry, scope, availability))
        .filter(|entry| entry.is_command() == actions.is_none())
        .filter(|entry| {
            group.is_none_or(|group| {
                entry
                    .command_name
                    .split_once(' ')
                    .is_some_and(|(head, _)| head == group)
            })
        })
        .collect();

    // A group's members match by their subcommand token, since the letters of
    // the group token, which every member shares, narrow nothing.
    let (query, offset) = match (actions, group) {
        (Some(rest), _) => (rest, 0),
        (None, Some(group)) => (
            input.split_once(' ').map_or("", |(_, rest)| rest),
            group.len() + 1,
        ),
        (None, None) => (input, 0),
    };
    filtered.clear();
    match_indices.clear();
    rank_entries(query, offset, visible, &users, filtered, match_indices);

    // Pin an exact name or alias match to the top so the displayed list agrees
    // with what Enter dispatches. `w` (SaveBuffer) and `o` (OpenFile) resolve by
    // alias, which the name-only fuzzy rank never surfaces first -- or at all,
    // when the name lacks the typed characters.
    let needle = actions.unwrap_or(input).trim();
    let pinned = match actions {
        Some(_) => lookup_action(needle),
        None => lookup_root(needle),
    };
    let pinned = pinned
        .filter(|pinned| offers(pinned, scope, availability))
        .map(PaletteCommand::Action)
        .or_else(|| {
            let user = users
                .iter()
                .find(|command| command.name.eq_ignore_ascii_case(needle));
            user.cloned().map(PaletteCommand::User)
        });
    if let Some(pinned) = pinned {
        let indices = match filtered
            .iter()
            .position(|command| same_command(command, &pinned))
        {
            Some(pos) => {
                filtered.remove(pos);
                match_indices.remove(pos)
            },
            None if pinned.name().eq_ignore_ascii_case(needle) => {
                (0..pinned.name().chars().count() as u32).collect()
            },
            None => Vec::new(),
        };
        filtered.insert(0, pinned);
        match_indices.insert(0, indices);
    }

    if actions.is_none() && group.is_none() && scope.lists_registry() {
        let row = PaletteCommand::Action(action_row());
        if needle.eq_ignore_ascii_case(ACTION_TOKEN) {
            filtered.insert(0, row);
            match_indices.insert(0, (0..ACTION_TOKEN.len() as u32).collect());
        } else {
            let matched = match fuzzy::match_and_rank(query, iter::once(((), ACTION_TOKEN))) {
                None => Some(Vec::new()),
                Some(matches) => matches.into_iter().next().map(|m| m.matched_indices),
            };
            if let Some(indices) = matched {
                filtered.push(row);
                match_indices.push(indices);
            }
        }
    }

    picker::nav_clamp(filtered.len(), selected);
}

/// Whether `a` and `b` name one command, the same registry entry or the same
/// user command.
fn same_command(a: &PaletteCommand, b: &PaletteCommand) -> bool {
    match (a, b) {
        (PaletteCommand::Action(a), PaletteCommand::Action(b)) => ptr::eq(*a, *b),
        (PaletteCommand::User(a), PaletteCommand::User(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Rank the registered `visible` and the user commands `users` against
/// `query` into `filtered` and `match_indices`, each name matched past its
/// first `offset` bytes.
///
/// A query with no atom lists every entry by priority and then by name, and
/// then the user commands in their order. A match ranks by its score, then by
/// priority, then by name. A user command ranks at the `Normal` priority,
/// because it has no priority of its own.
fn rank_entries(
    query: &str,
    offset: usize,
    visible: Vec<&'static registry::RegistryEntry>,
    users: &[Arc<UserCommand>],
    filtered: &mut Vec<PaletteCommand>,
    match_indices: &mut Vec<Vec<u32>>,
) {
    let items = visible
        .iter()
        .map(|&entry| (PaletteCommand::Action(entry), &entry.command_name[offset..]))
        .chain(users.iter().map(|command| {
            let name = command.name.get(offset..).unwrap_or("");
            (PaletteCommand::User(command.clone()), name)
        }));
    let Some(mut matches) = fuzzy::match_and_rank(query, items) else {
        let mut all = visible;
        all.sort_by_key(|e| (e.def.priority().ord(), e.command_name.as_str()));
        for entry in all {
            filtered.push(PaletteCommand::Action(entry));
            match_indices.push(Vec::new());
        }
        for command in users {
            filtered.push(PaletteCommand::User(command.clone()));
            match_indices.push(Vec::new());
        }
        return;
    };

    let priority = |command: &PaletteCommand| match command {
        PaletteCommand::Action(entry) => entry.def.priority().ord(),
        PaletteCommand::User(_) => ActionPriority::Normal.ord(),
    };
    matches.sort_by(|a, b| {
        b.score.cmp(&a.score).then_with(|| {
            priority(&a.item)
                .cmp(&priority(&b.item))
                .then_with(|| a.item.name().cmp(b.item.name()))
        })
    });
    for m in matches {
        filtered.push(m.item);
        match_indices.push(
            m.matched_indices
                .into_iter()
                .map(|index| index + offset as u32)
                .collect(),
        );
    }
}

/// The rows of the palette's doc, [`PIXEL_DOC_ROWS`] for a doc that lays its
/// lines out by `pixels` and [`DOC_ROWS`] for one on whole cells.
pub(crate) fn doc_rows(pixels: Option<RowMetrics>) -> u16 {
    match pixels {
        Some(_) => PIXEL_DOC_ROWS,
        None => DOC_ROWS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli_spec::{self, CARGO_HELP, RG_HELP},
        test_fixture::command_palette::{entries_for, names_for, GREET},
    };
    use stoat_action::ParamKind;

    /// A Run pane line resolves by its head. A command that takes no parameter
    /// resolves only with nothing after it, and a required parameter with no
    /// value is an error that names the head.
    #[test]
    fn resolve_line_reads_a_command_and_its_arguments() {
        let (ctx, commands) = (Availability::default(), CommandSet::default());
        let read = |text: &str| {
            resolve_line(text, &ctx, &commands).map(|line| {
                line.map(|line| match line {
                    RunLine::Action(entry, values) => (entry.def.name(), values),
                    RunLine::User(command, _) => panic!("`{}` is a user command", command.name),
                })
            })
        };
        assert_eq!(
            [
                "cd sub",
                "pwd",
                "pwd -P",
                "nosuchword x",
                "cd",
                "review a b c",
            ]
            .map(read),
            [
                Some(Ok(("SetCwd", vec![ParamValue::String("sub".to_owned())]))),
                Some(Ok(("ShowCwd", Vec::new()))),
                None,
                None,
                Some(Err("cd: path is missing".to_owned())),
                Some(Err("review: no parameter takes `c`".to_owned())),
            ],
        );
    }

    /// Each refusal of the tokens of a command with more than one parameter
    /// reads as one line, which the Run pane prompt's status names its head
    /// before.
    #[test]
    fn args_errors_read_as_one_line_each() {
        let errors = [
            ArgsError::Invalid {
                param: "count",
                arg: "x".to_owned(),
            },
            ArgsError::Missing { param: "rev" },
            ArgsError::Extra {
                arg: "y".to_owned(),
            },
        ];
        assert_eq!(
            errors.map(|err| err.to_string()),
            [
                "cannot parse `x` as count",
                "rev is missing",
                "no parameter takes `y`"
            ],
        );
    }

    /// A line's head is its first word, past leading whitespace, or the
    /// `action` token with the name after it.
    #[test]
    fn line_head_takes_the_action_token_with_its_name() {
        assert_eq!(
            ["cd sub", "action focus-left x", "", "  git log", "action",].map(line_head),
            ["cd", "action focus-left", "", "git", "action"],
        );
    }

    /// The def name of the action that `command` names. These tests resolve
    /// over no user command, so a user command fails the test.
    fn action_name(command: PaletteCommand) -> &'static str {
        match command {
            PaletteCommand::Action(entry) => entry.def.name(),
            PaletteCommand::User(command) => panic!("`{}` is a user command", command.name),
        }
    }

    /// The action names the palette lists under `scope` for `text`, at the root
    /// and then under the `action` token. Use this for availability
    /// assertions, which are about which actions appear rather than how they
    /// are spelled or which list holds them.
    fn action_names_for_scope(
        text: &str,
        scope: PaletteScope,
        availability: &Availability,
    ) -> Vec<&'static str> {
        let actions = format!("{ACTION_TOKEN} {text}");
        entries_for(text, scope, availability)
            .into_iter()
            .chain(entries_for(&actions, scope, availability))
            .map(|e| e.def.name())
            .collect()
    }

    fn priority_ord_of(command_name: &str) -> u8 {
        registry::all()
            .find(|e| e.command_name == command_name)
            .unwrap_or_else(|| panic!("action {command_name} not registered"))
            .def
            .priority()
            .ord()
    }

    fn pos_in(listed: &[&'static str], name: &str) -> usize {
        listed
            .iter()
            .position(|n| *n == name)
            .unwrap_or_else(|| panic!("{name} missing from listing"))
    }

    #[test]
    fn empty_filter_groups_by_priority_then_alphabetical() {
        let listed = names_for("");
        assert!(listed.contains(&"quit"));
        assert!(listed.contains(&"open"));
        assert!(!listed.contains(&"open-command-palette"));
        assert_eq!(
            listed.last(),
            Some(&"action"),
            "the action row ends the list"
        );

        let commands = &listed[..listed.len() - 1];
        let listed_with_prio: Vec<(u8, &&'static str)> =
            commands.iter().map(|n| (priority_ord_of(n), n)).collect();
        let mut sorted = listed_with_prio.clone();
        sorted.sort();
        assert_eq!(
            listed_with_prio, sorted,
            "listing not sorted by (priority, command name)"
        );
    }

    #[test]
    fn priority_orders_within_prefix_tier() {
        let listed = names_for("");
        // `write` is Common and `version` is Normal. Alphabetically `version`
        // comes first, so priority alone puts `write` ahead of it.
        assert!(pos_in(&listed, "write") < pos_in(&listed, "version"));
    }

    #[test]
    fn tier_boundary_dominates_priority() {
        // `OpenRun` is Common but matches `run` only as a substring. So it
        // sinks below every prefix-tier match regardless of that match's
        // priority, such as the Normal `RunSubmit`.
        let listed = names_for("action run");
        let open_run = pos_in(&listed, "open-run");
        assert!(pos_in(&listed, "run-submit") < open_run);
        assert!(pos_in(&listed, "run-history-next") < open_run);
    }

    #[test]
    fn fuzzy_matches_noncontiguous_subsequence() {
        // `:qa` matches `QuitAll` via subsequence Q(0),A(4); `Quit` has no `a`.
        let listed = names_for("qa");
        assert!(listed.contains(&"quit-all"), "QuitAll must match via fuzzy");
        assert!(
            !listed.contains(&"quit"),
            "Quit lacks 'a' and must not match"
        );
    }

    #[test]
    fn tiers_order_prefix_then_substring_then_fuzzy() {
        // For query `re`:
        // - `reload` starts with "re" (prefix).
        // - `git review` contains "re" as a non-prefix substring.
        // - `write` has r(1),e(4) as a subsequence, no "re" substring.
        let listed = names_for("re");
        let prefix = pos_in(&listed, "reload");
        let substring = pos_in(&listed, "git review");
        let fuzzy = pos_in(&listed, "write");
        assert!(prefix < substring, "prefix ranks above substring");
        assert!(substring < fuzzy, "substring ranks above fuzzy");
    }

    #[test]
    fn multi_token_query_matches_in_either_order() {
        // `changed-files` contains both `changed` and `files` tokens. Pattern
        // splits on whitespace, so the order of tokens does not change
        // the hit set.
        let forward = names_for("changed files");
        let reverse = names_for("files changed");
        assert!(forward.contains(&"changed-files"));
        assert!(reverse.contains(&"changed-files"));
    }

    #[test]
    fn whitespace_only_query_lists_all_actions() {
        // Whitespace-only query has no atoms; falls through to the
        // empty-needle path that lists everything.
        let blank = names_for("   ");
        let empty = names_for("");
        assert_eq!(blank, empty);
    }

    #[test]
    fn alphabetical_within_same_priority() {
        let listed = names_for("");
        assert!(pos_in(&listed, "minimap") < pos_in(&listed, "open"));
        assert!(pos_in(&listed, "open") < pos_in(&listed, "write"));
    }

    #[test]
    fn prefix_filter_ranks_first() {
        let listed = names_for("action foc");
        assert!(listed.contains(&"focus-left"));
        let first_non_prefix = listed.iter().position(|n| !n.starts_with("focus"));
        if let Some(idx) = first_non_prefix {
            assert!(
                listed[idx..].iter().all(|n| !n.starts_with("focus")),
                "prefix matches must come before any fuzzy matches",
            );
        }
    }

    #[test]
    fn exact_alias_match_pins_to_top() {
        assert_eq!(
            names_for("w").first().copied(),
            Some("write"),
            "`w` is SaveBuffer's alias and must pin to the top",
        );
        assert_eq!(
            names_for("o").first().copied(),
            Some("open"),
            "`o` is OpenFile's alias and must pin to the top",
        );
    }

    /// The full name and the alias of a two-token command each pin it, by its
    /// full name, to the top row.
    #[test]
    fn a_two_token_name_and_its_alias_pin_the_command() {
        assert_eq!(
            ["git log", "git ls"].map(|text| names_for(text).first().copied()),
            [Some("git log"); 2],
        );
    }

    /// A group token and a space list every command of the group, by priority
    /// and then name, and nothing outside it.
    #[test]
    fn a_group_token_lists_only_its_commands() {
        let mut members: Vec<&registry::RegistryEntry> = registry::all()
            .filter(|entry| entry.def.palette_visible() && entry.command_name.starts_with("git "))
            .collect();
        members.sort_by_key(|entry| (entry.def.priority().ord(), entry.command_name.as_str()));
        let members: Vec<&str> = members
            .iter()
            .map(|entry| entry.command_name.as_str())
            .collect();
        assert_eq!((members.len() >= 2, names_for("git ")), (true, members));
    }

    /// The text after a group token narrows the group by each member's
    /// subcommand token, so `i`, a letter of the group token, leaves out
    /// `log`. A member's alias pins the member, the group token ignores case,
    /// and a token with no space lists outside the group. A match position
    /// indexes the whole name, so the `l` of `git log` sits at 4.
    #[test]
    fn the_text_after_a_group_token_narrows_the_group() {
        let narrowed = names_for("git l");
        let outside = names_for("gi");
        let positions = {
            let (mut filtered, mut match_indices, mut selected) = (Vec::new(), Vec::new(), 0);
            let ctx = Availability::default();
            let group = input_group("git l", &ctx, &CommandSet::default());
            refilter(
                "git l",
                group,
                PaletteScope::All,
                &ctx,
                &CommandSet::default(),
                &mut filtered,
                &mut match_indices,
                &mut selected,
            );
            filtered
                .iter()
                .position(|command| command.name() == "git log")
                .map(|at| match_indices[at].clone())
        };
        assert_eq!(
            (
                narrowed.iter().all(|name| name.starts_with("git ")),
                narrowed.contains(&"git log"),
                names_for("git i").contains(&"git log"),
                names_for("git ls").first().copied(),
                names_for("GIT ") == names_for("git "),
                outside.iter().any(|name| !name.starts_with("git ")),
                positions,
            ),
            (
                true,
                true,
                false,
                Some("git log"),
                true,
                true,
                Some(vec![4])
            ),
        );
    }

    /// The root lists the commands and ends in the `action` row, and it lists
    /// no internal action.
    #[test]
    fn the_root_lists_commands_and_ends_in_the_action_row() {
        let listed = names_for("");
        assert_eq!(
            (
                ["open", "quit", "run"].map(|name| listed.contains(&name)),
                listed.contains(&"focus-left"),
                listed.last(),
            ),
            ([true; 3], false, Some(&"action")),
        );
    }

    /// The word `action` puts the `action` row first, ahead of a command whose
    /// name also matches it, such as `walkthrough-description`. So Enter opens
    /// the list of the internal actions.
    #[test]
    fn the_word_action_puts_the_action_row_first() {
        assert_eq!(names_for("action").first(), Some(&"action"));
    }

    /// The `action` token lists the internal actions, and neither the commands
    /// nor the `action` row.
    #[test]
    fn the_action_token_lists_the_internal_actions() {
        let listed = names_for("action ");
        assert_eq!(
            (
                ["focus-left", "close-pane"].map(|name| listed.contains(&name)),
                ["open", "action"].map(|name| listed.contains(&name)),
            ),
            ([true; 2], [false; 2]),
        );
    }

    /// An internal action resolves under the `action` token, by its kebab or
    /// its PascalCase name, and nowhere else. A hidden action resolves under no
    /// token, and a command resolves at the root.
    #[test]
    fn an_internal_action_resolves_only_under_the_action_token() {
        let ctx = Availability::default();
        let split = |text| {
            split_head(text, &ctx, &CommandSet::default())
                .map(|(command, head, tail)| (action_name(command), head, tail))
        };
        assert_eq!(
            [
                "focus-left",
                "action open x",
                "action ",
                "action picker-next",
                "action focus-left",
                "action rename-workspace new name",
                "action RenameWorkspace x",
                "OpenFile a",
            ]
            .map(split),
            [
                None,
                None,
                None,
                None,
                Some(("FocusLeft", "action focus-left", "")),
                Some(("RenameWorkspace", "action rename-workspace", "new name")),
                Some(("RenameWorkspace", "action RenameWorkspace", "x")),
                Some(("OpenFile", "OpenFile", "a")),
            ],
        );
    }

    /// The user commands that `source` declares, over no embedded command.
    fn user_commands(source: &str) -> CommandSet {
        let config = |source| stoat_config::parse(source).0.expect("the config parses");
        let (set, errors) = CommandSet::build((&config(""), ""), Some((&config(source), source)));
        assert_eq!(errors, Vec::new(), "the commands load");
        set
    }

    #[test]
    fn split_user_args_gives_the_last_argument_the_rest() {
        assert_eq!(
            [
                split_user_args("a  b c", 2),
                split_user_args("a", 2),
                split_user_args(" x y ", 1),
            ],
            [vec!["a", "b c"], vec!["a"], vec!["x y"]],
        );
    }

    #[test]
    fn current_user_arg_splits_before_the_argument_in_entry() {
        assert_eq!(
            [
                current_user_arg("src/ma", 1),
                current_user_arg("my file", 1),
                current_user_arg("a", 2),
                current_user_arg("a  b c", 2),
                current_user_arg("a b ", 3),
                current_user_arg(" x", 1),
            ],
            [
                ("", "src/ma"),
                ("", "my file"),
                ("", "a"),
                ("a  ", "b c"),
                ("a b ", ""),
                (" ", "x"),
            ],
        );
    }

    /// A user command's name resolves as a command token with no ghost, and no
    /// head under the `action` token names one.
    #[test]
    fn a_user_command_head_resolves_as_a_command_token() {
        let commands = user_commands(GREET);
        let ctx = Availability::default();
        let resolved =
            resolve_typed("greet x", PaletteScope::All, &ctx, &commands).expect("a command token");
        let user = match &resolved.entry {
            PaletteCommand::User(command) => Some(command.name.as_str()),
            PaletteCommand::Action(_) => None,
        };
        assert_eq!(
            (
                user,
                resolved.head_chars,
                resolved.ghost.as_str(),
                resolve_command("action greet", &ctx, &commands).is_none(),
            ),
            (Some("greet"), 5, "", true),
        );
    }

    /// With a block command and a `cli` command, the Cli scope follows the
    /// Config scope in the cycle. Each lists and counts its own kind of user
    /// command alone. With a `cli` command alone, the cycle holds no Config
    /// scope.
    #[test]
    fn the_cli_scope_joins_the_cycle_and_lists_the_wrap_commands_alone() {
        let both = user_commands(&format!("{GREET}\ncommand rg = cli(\"rg\");"));
        let ctx = Availability::default();
        let listed = |scope| {
            let (mut filtered, mut indices, mut selected) = (Vec::new(), Vec::new(), 0);
            refilter(
                "",
                None,
                scope,
                &ctx,
                &both,
                &mut filtered,
                &mut indices,
                &mut selected,
            );
            let names: Vec<String> = filtered
                .iter()
                .map(|command| command.name().to_owned())
                .collect();
            (names, scope_offering(scope, &ctx, &both))
        };
        let cycle = PaletteScope::cycle(&both);
        assert_eq!(
            (
                PaletteScope::Active.next_names(&cycle),
                cycle,
                listed(PaletteScope::Config),
                listed(PaletteScope::Cli),
                PaletteScope::cycle(&user_commands("command rg = cli(\"rg\");")),
            ),
            (
                "all / config / cli".to_owned(),
                vec![
                    PaletteScope::Active,
                    PaletteScope::All,
                    PaletteScope::Config,
                    PaletteScope::Cli
                ],
                (vec!["greet".to_owned()], (1, 0)),
                (vec!["rg".to_owned()], (1, 0)),
                vec![PaletteScope::Active, PaletteScope::All, PaletteScope::Cli],
            ),
        );
    }

    /// A free word after a subcommand lists nothing, and a tool with no
    /// subcommand lists none for its first word.
    #[test]
    fn cli_list_kind_follows_the_word_in_entry() {
        let cargo = cli_spec::parse_help(CARGO_HELP);
        let rg = cli_spec::parse_help(RG_HELP);
        let subcommands = Some(CliListKind::Subcommands);
        let flags = Some(CliListKind::Flags);
        assert_eq!(
            (
                ["", "t", "test -", "-", "test foo"].map(|tail| cli_list_kind(&cargo, tail)),
                cli_list_kind(&rg, ""),
            ),
            ([subcommands, subcommands, flags, flags, None], None),
        );
    }

    #[test]
    fn a_unique_prefix_of_a_user_command_shows_its_ghost() {
        let commands = user_commands(GREET);
        let resolved = resolve_typed(
            "gre",
            PaletteScope::All,
            &Availability::default(),
            &commands,
        )
        .expect("a command token");
        let user = match &resolved.entry {
            PaletteCommand::User(command) => Some(command.name.as_str()),
            PaletteCommand::Action(_) => None,
        };
        assert_eq!(
            (user, resolved.head_chars, resolved.ghost.as_str()),
            (Some("greet"), 3, "et"),
        );
    }

    /// Rows that replace a ranked list rank against its query at once, with
    /// the selection on the best row.
    #[test]
    fn set_rows_ranks_the_rows_against_the_last_query() {
        let row = |label: &str| ArgRow {
            label: label.to_owned(),
            insert: label.to_owned(),
            value_name: None,
            description: String::new(),
        };
        let mut list = ArgList::default();
        list.refilter("bet");
        list.set_rows(vec![row("alpha"), row("beta")]);
        assert_eq!(
            (list.filtered.clone(), list.selected_row()),
            (vec![1], Some(&row("beta")))
        );
    }

    /// A saved line whose first word names an internal action and no command
    /// gains the `action` token, and any other line stays as it is.
    #[test]
    fn an_old_history_line_of_an_internal_action_gains_the_action_token() {
        let lines = [
            "FocusLeft",
            "RenameWorkspace foo",
            "cd /x",
            "w",
            "git log main",
            "nonsense",
        ];
        assert_eq!(
            lines.map(|line| migrate_history_line(line.to_owned())),
            [
                "action FocusLeft",
                "action RenameWorkspace foo",
                "cd /x",
                "w",
                "git log main",
                "nonsense",
            ]
            .map(String::from),
        );
    }

    /// A typed head names its command by the head that `split_head` finds, by
    /// the whole text as a name or an alias, or as the one command whose name
    /// it starts. A prefix with whitespace in it names no command, so `git lo`
    /// names none although only `git log` starts with it. The `action` row
    /// takes part as a command, so `act` names it, and an internal action such
    /// as `focus-left` names nothing at the root. The ghost completes the
    /// command's name, or names it after a separator when the head is no
    /// prefix of it.
    #[test]
    fn a_typed_head_resolves_by_name_alias_or_unique_prefix() {
        let ctx = Availability::default();
        let resolved = |text: &str| {
            let name = named_command(text, PaletteScope::All, &ctx, &CommandSet::default())
                .map(|(command, _)| action_name(command));
            let shown = resolve_typed(text, PaletteScope::All, &ctx, &CommandSet::default());
            name.zip(shown)
                .map(|(name, shown)| (name, shown.head_chars, shown.ghost))
        };
        let texts = [
            "o",
            "open",
            "o src",
            "wq",
            "git ls main",
            "git st",
            "quit-al",
            "wri",
            "zz",
            "git ",
            "git lo",
            "act",
            "focus-left",
        ];

        assert_eq!(
            texts.map(resolved),
            [
                Some(("OpenFile", 1, "pen".to_owned())),
                Some(("OpenFile", 4, String::new())),
                Some(("OpenFile", 1, "pen".to_owned())),
                Some(("WriteQuit", 2, " \u{b7} write-quit".to_owned())),
                Some(("GitLs", 6, " \u{b7} git log".to_owned())),
                Some(("GitStatus", 6, "atus".to_owned())),
                Some(("QuitAll", 7, "l".to_owned())),
                None,
                None,
                None,
                None,
                Some(("action", 3, "ion".to_owned())),
                None,
            ],
        );
    }

    /// A two-token head reads its argument after the second token. A head with
    /// no command behind it parses to none, and a one-token head keeps every
    /// later space in its argument.
    #[test]
    fn a_two_token_head_parses_ahead_of_its_first_token() {
        let parsed = |text: &'static str| {
            parse_command(text, &Availability::default(), &CommandSet::default())
                .map(|(command, tail)| (action_name(command), tail))
        };
        assert_eq!(
            [
                "git log main",
                "git ls main",
                "git ls ",
                "git",
                "git ",
                "o src/a b"
            ]
            .map(parsed),
            [
                Some(("GitLs", "main")),
                Some(("GitLs", "main")),
                Some(("GitLs", "")),
                None,
                None,
                Some(("OpenFile", "src/a b")),
            ],
        );
    }

    /// A command that takes no argument is whole with no space after it, so
    /// `review done` ends a review where `review feature` names a revision, and
    /// `git rebase continue` never reads as `git rebase` with an argument. One
    /// that takes an argument still waits for the space, so `git log` stays
    /// filter text for the git group.
    #[test]
    fn a_whole_command_with_no_argument_wins_over_a_shorter_head() {
        let split = |text: &'static str| {
            split_head(text, &Availability::default(), &CommandSet::default())
                .map(|(command, head, tail)| (action_name(command), head, tail))
        };
        assert_eq!(
            [
                "review done",
                "review feature",
                "git log",
                "git rebase continue",
                "git rebase main",
                "git stash",
                "git stash push wip",
            ]
            .map(split),
            [
                Some(("ReviewDone", "review done", "")),
                Some(("Review", "review", "feature")),
                None,
                Some(("GitRebaseContinue", "git rebase continue", "")),
                Some(("GitRebase", "git rebase", "main")),
                Some(("GitStash", "git stash", "")),
                Some(("GitStashPush", "git stash push", "wip")),
            ],
        );
        assert_eq!(names_for("git rebase c"), ["git rebase continue"]);
    }

    #[test]
    fn substring_filter_after_prefix() {
        let listed = names_for("action pane");
        // ClosePane has "Pane" as a substring but not as a prefix.
        assert!(listed.contains(&"close-pane"));
    }

    #[test]
    fn case_insensitive_filter() {
        assert_eq!(
            names_for("quit"),
            vec![
                "quit",
                "quit-all",
                "force-quit",
                "force-quit-all",
                "force-write-quit",
                "write-quit"
            ]
        );
    }

    #[test]
    fn refilter_clamps_selected_when_results_shrink() {
        let mut filtered = Vec::new();
        let mut match_indices = Vec::new();
        let mut selected = 7;
        refilter(
            "quit",
            None,
            PaletteScope::All,
            &Availability::default(),
            &CommandSet::default(),
            &mut filtered,
            &mut match_indices,
            &mut selected,
        );
        assert_eq!(filtered.len(), 6);
        assert_eq!(selected, 5);
    }

    #[test]
    fn active_scope_default_availability_hides_contextual_actions() {
        let listed = action_names_for_scope("", PaletteScope::Active, &Availability::default());
        for name in [
            "AbortRebase",
            "ExecuteRebase",
            "RewordConfirm",
            "RewordAbort",
            "RebaseContinue",
            "RebaseConflictTakeOurs",
            "RebaseConflictApply",
            "ReviewStageChunk",
            "ReviewApplyStaged",
            "CommitsNext",
            "CommitsOpenReview",
            "RunSubmit",
            "EnterRebase",
            "CloseDiffChanges",
            "DiffChangesNext",
            "DiffChangesExpandUp",
            "DiffChangesExpandDown",
            "DiffChangesExpandAll",
            "DiffChangesCollapse",
        ] {
            assert!(!listed.contains(&name), "{name} unexpectedly visible");
        }
        for name in [
            "Quit",
            "OpenFile",
            "DiffFiles",
            "DiffChanges",
            "OpenCommits",
            "FocusLeft",
        ] {
            assert!(
                listed.contains(&name),
                "{name} missing from applicable list"
            );
        }
    }

    #[test]
    fn active_scope_in_rebase_plan_surfaces_rebase_actions() {
        let ctx = Availability {
            in_rebase_plan: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in [
            "AbortRebase",
            "ExecuteRebase",
            "SetRebaseOpPick",
            "SetRebaseOpSquash",
        ] {
            assert!(listed.contains(&name), "{name} missing when in_rebase_plan");
        }
        assert!(!listed.contains(&"RewordConfirm"));
        assert!(!listed.contains(&"RebaseConflictApply"));
    }

    #[test]
    fn active_scope_in_reword_surfaces_reword_actions() {
        let ctx = Availability {
            in_rebase_exec: true,
            in_rebase_reword: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in ["RewordConfirm", "RewordAbort", "RebaseContinue"] {
            assert!(listed.contains(&name), "{name} missing in reword");
        }
        assert!(!listed.contains(&"AbortRebase"));
    }

    #[test]
    fn active_scope_lists_the_pair_diff_only_with_a_pair() {
        let lists_it = |ctx: &Availability| {
            action_names_for_scope("", PaletteScope::Active, ctx).contains(&"DiffPair")
        };
        assert_eq!(
            [
                lists_it(&Availability::default()),
                lists_it(&Availability {
                    pair_open: true,
                    ..Availability::default()
                }),
            ],
            [false, true],
        );
    }

    /// The git group acts on the workspace's repository, so the Active scope
    /// lists its commands only inside one, the rebase continue and abort
    /// commands only while a rebase runs there, and the merge abort and
    /// continue commands only while a merge is in progress. The All scope lists
    /// them anywhere.
    #[test]
    fn active_scope_lists_the_git_group_only_in_a_repository() {
        let git_group = |scope, ctx: Availability| {
            let mut names: Vec<&str> = entries_for("", scope, &ctx)
                .into_iter()
                .filter(|entry| entry.command_name.starts_with("git "))
                .map(|entry| entry.def.name())
                .collect();
            names.sort_unstable();
            names
        };
        let group = vec![
            "GitAdd",
            "GitAmend",
            "GitBranch",
            "GitCheckout",
            "GitCommit",
            "GitDiff",
            "GitDiffCached",
            "GitLs",
            "GitMerge",
            "GitMergeAbort",
            "GitMergeContinue",
            "GitRebase",
            "GitRebaseAbort",
            "GitRebaseContinue",
            "GitReview",
            "GitStash",
            "GitStashList",
            "GitStashPop",
            "GitStashPush",
            "GitStatus",
            "ToggleBlame",
        ];
        let without = |left_out: &[&str]| -> Vec<&str> {
            group
                .iter()
                .copied()
                .filter(|name| !left_out.contains(name))
                .collect()
        };
        let rebase_pair = ["GitRebaseAbort", "GitRebaseContinue"];
        let merge_pair = ["GitMergeAbort", "GitMergeContinue"];
        let in_repo = Availability {
            in_repo: true,
            ..Availability::default()
        };
        let rebasing = Availability {
            in_rebase_exec: true,
            ..in_repo
        };
        let merging = Availability {
            in_merge: true,
            ..in_repo
        };
        // A merge the last tally read, with the root since moved out of the
        // repository.
        let stale_merge = Availability {
            in_merge: true,
            ..Availability::default()
        };
        assert_eq!(
            [
                git_group(PaletteScope::Active, Availability::default()),
                git_group(PaletteScope::Active, in_repo),
                git_group(PaletteScope::Active, rebasing),
                git_group(PaletteScope::Active, merging),
                git_group(PaletteScope::Active, stale_merge),
                git_group(PaletteScope::All, Availability::default()),
            ],
            [
                Vec::new(),
                without(&[rebase_pair, merge_pair].concat()),
                without(&merge_pair),
                without(&rebase_pair),
                Vec::new(),
                group.clone(),
            ],
        );
    }

    #[test]
    fn active_scope_in_conflict_surfaces_conflict_actions() {
        let ctx = Availability {
            in_rebase_exec: true,
            in_conflict: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in [
            "RebaseConflictTakeOurs",
            "RebaseConflictTakeTheirs",
            "RebaseConflictApply",
            "RebaseConflictAbort",
        ] {
            assert!(listed.contains(&name), "{name} missing in conflict");
        }
        assert!(!listed.contains(&"RewordConfirm"));
    }

    #[test]
    fn active_scope_diff_view_surfaces_move_actions() {
        let ctx = Availability {
            diff_view_open: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in [
            "JumpToMoveSource",
            "JumpToMoveTarget",
            "QueryMoveRelationships",
        ] {
            assert!(
                listed.contains(&name),
                "{name} missing when the diff view is open"
            );
        }
        assert!(!listed.contains(&"CommitsNext"));
    }

    #[test]
    fn active_scope_commits_open_surfaces_commits_actions() {
        let ctx = Availability {
            commits_open: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in ["CommitsNext", "CommitsOpenReview", "EnterRebase"] {
            assert!(listed.contains(&name), "{name} missing when commits_open");
        }
        assert!(!listed.contains(&"ReviewStageChunk"));
    }

    #[test]
    fn active_scope_diff_changes_open_surfaces_diff_changes_actions() {
        let ctx = Availability {
            diff_changes_open: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in [
            "CloseDiffChanges",
            "DiffChangesNext",
            "DiffChangesOpen",
            "DiffChangesExpandUp",
            "DiffChangesExpandDown",
            "DiffChangesExpandAll",
            "DiffChangesCollapse",
            "DiffChanges",
        ] {
            assert!(
                listed.contains(&name),
                "{name} missing when diff_changes_open"
            );
        }
        assert!(!listed.contains(&"CommitsNext"));
    }

    #[test]
    fn active_scope_run_focused_surfaces_run_actions() {
        let ctx = Availability {
            run_focused: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("", PaletteScope::Active, &ctx);
        for name in ["RunSubmit", "RunInterrupt"] {
            assert!(listed.contains(&name), "{name} missing when run_focused");
        }
    }

    #[test]
    fn all_scope_shows_contextual_actions_regardless_of_state() {
        let listed = action_names_for_scope("", PaletteScope::All, &Availability::default());
        for name in [
            "AbortRebase",
            "RewordConfirm",
            "RebaseConflictApply",
            "JumpToMoveSource",
            "CommitsNext",
            "RunSubmit",
        ] {
            assert!(listed.contains(&name), "{name} missing in All scope");
        }
    }

    /// These take a workdir and a revision, which nobody can type at the
    /// palette, so they stay hidden even in the scope that shows everything
    /// else. The commits view dispatches them directly.
    #[test]
    fn commands_taking_untypable_params_stay_out_of_the_palette() {
        let listed = action_names_for_scope("", PaletteScope::All, &Availability::default());
        for name in ["OpenReviewCommit", "OpenReviewCommitRange"] {
            assert!(!listed.contains(&name), "{name} must not be listed");
        }
    }

    #[test]
    fn every_registered_action_is_available_when_all_flags_set() {
        let ctx = Availability {
            in_rebase_plan: true,
            in_rebase_exec: true,
            in_rebase_reword: true,
            in_conflict: true,
            diff_view_open: true,
            commits_open: true,
            diff_changes_open: true,
            review_walk_open: true,
            walkthrough_open: true,
            run_focused: true,
            pair_open: true,
            in_repo: true,
            in_merge: true,
        };
        for entry in registry::all() {
            assert!(
                action_is_available(entry.def.kind(), &ctx),
                "{} missing from availability predicate",
                entry.def.name(),
            );
        }
    }

    #[test]
    fn the_active_scope_lists_walk_actions_only_during_a_walk() {
        let walking = Availability {
            review_walk_open: true,
            ..Availability::default()
        };
        let listed = action_names_for_scope("review", PaletteScope::Active, &walking);
        assert!(listed.contains(&"ReviewNextCommit"));

        let idle = action_names_for_scope("review", PaletteScope::Active, &Availability::default());
        assert!(
            !idle.contains(&"ReviewNextCommit"),
            "outside a walk the Active scope hides it"
        );
    }

    #[test]
    fn chosen_value_cuts_a_revision_row_at_its_sha() {
        assert_eq!(
            [
                chosen_value(ValueSource::Revisions, "c2 chore: tweak a"),
                chosen_value(ValueSource::Revisions, "main"),
                chosen_value(ValueSource::Branches, "c2 chore"),
            ],
            ["c2", "main", "c2 chore"],
        );
    }

    /// A required revision and an optional count, standing in for a command
    /// with two parameters.
    const REV_AND_COUNT: &[ParamDef] = &[
        ParamDef {
            name: "rev",
            kind: ParamKind::String,
            value_source: ValueSource::Revisions,
            required: true,
            description: "",
        },
        ParamDef {
            name: "count",
            kind: ParamKind::Number,
            value_source: ValueSource::None,
            required: false,
            description: "",
        },
    ];

    #[test]
    fn arg_index_counts_the_token_being_typed() {
        assert_eq!(
            ["", "a", "a ", "a b", "a b "].map(arg_index),
            [0, 0, 1, 1, 2]
        );
    }

    #[test]
    fn split_last_token_keeps_the_text_before_the_token() {
        assert_eq!(
            ["feature ma", "feature ", "feature", "", "a  b"].map(split_last_token),
            [
                ("feature ", "ma"),
                ("feature ", ""),
                ("", "feature"),
                ("", ""),
                ("a  ", "b"),
            ],
        );
    }

    #[test]
    fn param_at_gives_a_lone_parameter_every_index() {
        let names = |params: &'static [ParamDef]| {
            [0, 1, 2].map(|index| param_at(params, index).map(|param| param.name))
        };
        assert_eq!(
            [names(REV_AND_COUNT), names(&REV_AND_COUNT[..1])],
            [[Some("rev"), Some("count"), None], [Some("rev"); 3]],
        );
    }

    /// A picked row stands in for the token being typed, or follows the tokens
    /// after a trailing space.
    #[test]
    fn parse_args_reads_one_token_per_parameter() {
        let parse = |tail: &str, picked: Option<&str>| parse_args(REV_AND_COUNT, tail, picked);
        let rev = || ParamValue::String("feature".to_string());
        let count = || ParamValue::Number(4.0);
        assert_eq!(
            [
                parse("feature", None),
                parse("fea", Some("feature")),
                parse("feature 4", None),
                parse("feature ", Some("4")),
            ],
            [
                Ok((vec![rev()], "feature".to_string())),
                Ok((vec![rev()], "feature".to_string())),
                Ok((vec![rev(), count()], "feature 4".to_string())),
                Ok((vec![rev(), count()], "feature 4".to_string())),
            ],
        );
    }

    #[test]
    fn parse_args_refuses_what_no_parameter_takes() {
        assert_eq!(
            [
                parse_args(REV_AND_COUNT, "", None),
                parse_args(REV_AND_COUNT, "feature x", None),
                parse_args(REV_AND_COUNT, "feature 4 extra", None),
            ],
            [
                Err(ArgsError::Missing { param: "rev" }),
                Err(ArgsError::Invalid {
                    param: "count",
                    arg: "x".to_string()
                }),
                Err(ArgsError::Extra {
                    arg: "extra".to_string()
                }),
            ],
        );
    }
}
