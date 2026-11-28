use crate::{
    input_view::{InputView, SubmitTarget},
    keymap::{evaluate, Keymap, KeymapState, ResolvedAction, ResolvedArg, StateValue},
    workspace::Workspace,
};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
};
use stoat_action::{registry, ActionDef, ActionKind, ParamDef, ParamValue};
use stoat_config::{Predicate, Value};
use stoat_scheduler::Executor;

/// Synthetic [`ActionDef`] used to surface `SetMode` keybindings in help.
/// `SetMode` is handled specially in [`crate::app::Stoat::handle_key`] and
/// never reaches the action registry, so it needs a static def purely for
/// display.
#[derive(Debug)]
struct SetModeHelpDef;

impl ActionDef for SetModeHelpDef {
    fn name(&self) -> &'static str {
        "SetMode"
    }

    fn kind(&self) -> ActionKind {
        ActionKind::OpenHelp
    }

    fn params(&self) -> &'static [ParamDef] {
        SET_MODE_PARAMS
    }

    fn short_desc(&self) -> &'static str {
        "transition to a named mode"
    }

    fn long_desc(&self) -> &'static str {
        "Enter the named mode. Modes gate which keybindings are active: `normal` \
         is the base navigation mode, `insert` accepts raw character input, and \
         leader-style submodes like `space` chain into further bindings. The \
         target is the first argument."
    }

    fn palette_visible(&self) -> bool {
        false
    }
}

static SET_MODE_DEF: SetModeHelpDef = SetModeHelpDef;
static SET_MODE_PARAMS: &[ParamDef] = &[ParamDef {
    name: "mode",
    kind: stoat_action::ParamKind::String,
    value_source: stoat_action::ValueSource::None,
    required: true,
    description: "Name of the target mode (e.g. `normal`, `insert`, `space`).",
}];

pub struct Help {
    pub(crate) input: InputView,
    scope: HelpScope,
    snapshot_mode: String,
    active: Vec<(String, Vec<ResolvedAction>)>,
    /// Every keybinding that reaches each action, keyed by action name, indexed
    /// at open time. The detail pane lists a selected action's bindings from
    /// here.
    bindings: HashMap<String, Vec<HelpBinding>>,
    /// The context state captured at open, for evaluating a binding's
    /// conditions against where the user was.
    context: SnapshotState,
    entries: Vec<HelpEntry>,
    filtered: Vec<usize>,
    /// The lowercased search text that [`Self::filtered`] ran on, which the
    /// list marks where it occurs in each name.
    needle: String,
    selected: usize,
    pub detail_scroll: u16,
    /// Content-version stamp for the help-list pool, from the shared generation
    /// counter. Bumped when [`Self::last_filter_key`] shows the search inputs
    /// changed, so the per-frame version is O(1) instead of a walk of the whole
    /// filtered list.
    pub generation: u64,
    /// Hash of the last-refiltered search inputs (needle plus scope). Gates
    /// [`Self::generation`] so it bumps only on a real filter change, not on
    /// every per-frame refilter.
    last_filter_key: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpInput {
    Insert,
    Normal,
}

/// Derive the help "sub-mode" from the focused mode of the help search input.
///
/// `"insert"` maps to [`HelpInput::Insert`] (user is typing into the search
/// field); anything else maps to [`HelpInput::Normal`] (user is navigating
/// the list with hjkl).
pub fn help_input_mode(stoat_mode: &str) -> HelpInput {
    match stoat_mode {
        "insert" => HelpInput::Insert,
        _ => HelpInput::Normal,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelpScope {
    Active,
    All,
}

pub struct HelpEntry {
    pub def: &'static dyn ActionDef,
    pub key_label: Option<String>,
    pub bound_args: Vec<ResolvedArg>,
}

pub enum HelpOutcome {
    None,
    Close,
    Dispatch(&'static registry::RegistryEntry, Vec<ParamValue>),
}

/// A read-only [`KeymapState`] over the field values captured when help opened,
/// so a binding's conditions can be evaluated against the context the user was
/// in rather than the live state.
pub struct SnapshotState(pub HashMap<String, StateValue>);

impl KeymapState for SnapshotState {
    fn get(&self, field: &str) -> Option<&StateValue> {
        self.0.get(field)
    }
}

/// One keybinding that reaches an action, captured for the help detail pane.
///
/// `actions` is the binding's full sequence, so `AutoReload(follow)` stays
/// distinguishable from `AutoReload(on)`. `active` records whether every
/// predicate held in the context help captured at open.
pub struct HelpBinding {
    pub label: String,
    pub actions: Vec<ResolvedAction>,
    pub predicates: Vec<Predicate>,
    pub active: bool,
}

/// Index every keybinding by each action name in its sequence, so help can list
/// the keys reaching an action and whether their conditions hold in `context`.
pub fn build_help_bindings(
    keymap: &Keymap,
    context: &SnapshotState,
) -> HashMap<String, Vec<HelpBinding>> {
    let mut by_action: HashMap<String, Vec<HelpBinding>> = HashMap::new();
    for (key, predicates, actions) in keymap.bindings() {
        let active = predicates
            .iter()
            .all(|predicate| evaluate(predicate, context));
        let label = key.display_label();
        for action in actions {
            by_action
                .entry(action.name.clone())
                .or_default()
                .push(HelpBinding {
                    label: label.clone(),
                    actions: actions.to_vec(),
                    predicates: predicates.to_vec(),
                    active,
                });
        }
    }
    by_action
}

impl Help {
    pub fn new(
        snapshot_mode: &str,
        active: Vec<(String, Vec<ResolvedAction>)>,
        bindings: HashMap<String, Vec<HelpBinding>>,
        context: SnapshotState,
        ws: &mut Workspace,
        executor: Executor,
    ) -> Self {
        let input = InputView::create(ws, executor, SubmitTarget::HelpSearch, "", "insert");
        let mut help = Self {
            input,
            scope: HelpScope::Active,
            snapshot_mode: snapshot_mode.to_owned(),
            active,
            bindings,
            context,
            entries: Vec::new(),
            filtered: Vec::new(),
            needle: String::new(),
            selected: 0,
            detail_scroll: 0,
            generation: crate::picker::next_generation(),
            last_filter_key: 0,
        };
        help.rebuild_entries();
        help
    }

    pub fn input_text(&self, ws: &Workspace) -> String {
        self.input.text(ws)
    }

    /// Remove the underlying scratch editor. Called when the help modal is
    /// closed so the slot does not linger in the workspace.
    pub(crate) fn dispose(&self, ws: &mut Workspace) {
        self.input.dispose(ws);
    }

    pub fn scope(&self) -> HelpScope {
        self.scope
    }

    pub fn snapshot_mode(&self) -> &str {
        &self.snapshot_mode
    }

    /// Every keybinding that reaches `action_name`, or an empty slice. Ordered
    /// as the keymap compiled them.
    pub fn bindings_for(&self, action_name: &str) -> &[HelpBinding] {
        self.bindings.get(action_name).map_or(&[], Vec::as_slice)
    }

    /// The context state captured when help opened, for evaluating a binding's
    /// conditions against where the user was.
    pub fn context(&self) -> &SnapshotState {
        &self.context
    }

    pub fn entries(&self) -> &[HelpEntry] {
        &self.entries
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn entry_names(&self) -> Vec<&'static str> {
        self.filtered
            .iter()
            .filter_map(|&i| self.entries.get(i).map(|e| e.def.name()))
            .collect()
    }

    pub fn filtered(&self) -> &[usize] {
        &self.filtered
    }

    pub(crate) fn needle(&self) -> &str {
        &self.needle
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_entry(&self) -> Option<&HelpEntry> {
        let idx = *self.filtered.get(self.selected)?;
        self.entries.get(idx)
    }

    pub fn detail_scroll(&self) -> u16 {
        self.detail_scroll
    }

    /// Refilter the help entries against the current input text.
    ///
    /// `handle_insert_key` calls this after each key that edits the help input,
    /// so the list stays in sync without a dedicated post-edit hook. A paste
    /// edits the input with no such call, so submit and complete call this too
    /// before they read the selection.
    pub(crate) fn sync_filter(&mut self, ws: &Workspace) {
        self.refilter(ws);
    }

    pub(crate) fn dispatch_selected_pub(&self) -> HelpOutcome {
        self.dispatch_selected_inner()
    }

    pub fn move_selection(&mut self, delta: i32) {
        self.move_selection_inner(delta);
    }

    pub(crate) fn jump_selection(&mut self, target: usize) {
        self.jump_selection_inner(target);
    }

    pub(crate) fn scroll_detail(&mut self, delta: i32) {
        self.scroll_detail_inner(delta);
    }

    pub(crate) fn toggle_scope_pub(&mut self, ws: &Workspace) {
        self.toggle_scope(ws);
    }

    /// Replace the search input with the highlighted entry's action name and
    /// re-run the filter, leaving that entry selected.
    ///
    /// Returns whether anything was completed, which is `false` only for an
    /// empty list.
    ///
    /// Refiltering rebuilds the list sorted by name, so the selection cursor is
    /// repositioned onto the completed entry afterwards. It is tracked by its
    /// index into [`Self::entries`] rather than assumed to land at the top,
    /// because the active scope builds one entry per binding and so lists an
    /// action bound to two keys twice under the same name.
    pub(crate) fn complete_selected(&mut self, ws: &mut Workspace) -> bool {
        let Some(&entry_idx) = self.filtered.get(self.selected) else {
            return false;
        };
        let Some(name) = self.entries.get(entry_idx).map(|e| e.def.name()) else {
            return false;
        };

        self.input.replace_text(ws, name);
        self.refilter(ws);
        if let Some(row) = self.filtered.iter().position(|&i| i == entry_idx) {
            self.selected = row;
        }
        true
    }

    fn dispatch_selected_inner(&self) -> HelpOutcome {
        let Some(entry) = self.selected_entry() else {
            return HelpOutcome::None;
        };
        let registry_entry = match registry::lookup(entry.def.name()) {
            Some(e) => e,
            None => return HelpOutcome::None,
        };
        let params = entry.def.params();
        if params.is_empty() {
            return HelpOutcome::Dispatch(registry_entry, Vec::new());
        }
        if entry.bound_args.len() < params.len() {
            return HelpOutcome::None;
        }
        let mut values = Vec::with_capacity(params.len());
        for arg in &entry.bound_args {
            match arg_to_param_value(arg) {
                Some(v) => values.push(v),
                None => return HelpOutcome::None,
            }
        }
        HelpOutcome::Dispatch(registry_entry, values)
    }

    fn move_selection_inner(&mut self, delta: i32) {
        crate::picker::nav_move(self.filtered.len(), &mut self.selected, delta);
        self.detail_scroll = 0;
    }

    fn jump_selection_inner(&mut self, target: usize) {
        self.selected = target.min(self.filtered.len().saturating_sub(1));
        self.detail_scroll = 0;
    }

    fn scroll_detail_inner(&mut self, delta: i32) {
        if delta < 0 {
            self.detail_scroll = self.detail_scroll.saturating_sub((-delta) as u16);
        } else {
            self.detail_scroll = self.detail_scroll.saturating_add(delta as u16);
        }
    }

    fn toggle_scope(&mut self, ws: &Workspace) {
        self.scope = match self.scope {
            HelpScope::Active => HelpScope::All,
            HelpScope::All => HelpScope::Active,
        };
        self.entries = match self.scope {
            HelpScope::Active => build_active_entries(&self.active),
            HelpScope::All => build_all_entries(),
        };
        self.refilter(ws);
    }

    /// Rebuild entries from the current scope. Called at construction, before
    /// a workspace is available for reading the input rope, so the refilter
    /// step assumes an empty needle.
    fn rebuild_entries(&mut self) {
        self.entries = match self.scope {
            HelpScope::Active => build_active_entries(&self.active),
            HelpScope::All => build_all_entries(),
        };
        self.filtered = (0..self.entries.len()).collect();
        crate::picker::nav_clamp(self.filtered.len(), &mut self.selected);
        self.detail_scroll = 0;
    }

    fn refilter(&mut self, ws: &Workspace) {
        let needle = self.input.text(ws).to_lowercase();
        self.needle.clone_from(&needle);

        let key = {
            let mut hasher = DefaultHasher::new();
            needle.hash(&mut hasher);
            self.scope.hash(&mut hasher);
            hasher.finish()
        };
        if key != self.last_filter_key {
            self.last_filter_key = key;
            self.generation = crate::picker::next_generation();
        }

        if needle.is_empty() {
            // Preserve entries order (sorted by key label for Active, by name
            // for All) so users see a stable reference shape before typing.
            self.filtered = (0..self.entries.len()).collect();
            crate::picker::nav_clamp(self.filtered.len(), &mut self.selected);
            self.detail_scroll = 0;
            return;
        }

        let mut prefix_name: Vec<usize> = Vec::new();
        let mut substring_name: Vec<usize> = Vec::new();
        let mut key_match: Vec<usize> = Vec::new();
        let mut short_match: Vec<usize> = Vec::new();
        let mut long_match: Vec<usize> = Vec::new();

        for (i, entry) in self.entries.iter().enumerate() {
            let name_lc = entry.def.name().to_lowercase();
            if name_lc.starts_with(&needle) {
                prefix_name.push(i);
                continue;
            }
            if name_lc.contains(&needle) {
                substring_name.push(i);
                continue;
            }
            if let Some(label) = entry.key_label.as_deref()
                && label.to_lowercase().contains(&needle)
            {
                key_match.push(i);
                continue;
            }
            if entry.def.short_desc().to_lowercase().contains(&needle) {
                short_match.push(i);
                continue;
            }
            if entry.def.long_desc().to_lowercase().contains(&needle) {
                long_match.push(i);
            }
        }

        let sort = |v: &mut Vec<usize>, entries: &[HelpEntry]| {
            v.sort_by(|&a, &b| entries[a].def.name().cmp(entries[b].def.name()));
        };
        sort(&mut prefix_name, &self.entries);
        sort(&mut substring_name, &self.entries);
        sort(&mut key_match, &self.entries);
        sort(&mut short_match, &self.entries);
        sort(&mut long_match, &self.entries);

        let mut filtered = prefix_name;
        filtered.extend(substring_name);
        filtered.extend(key_match);
        filtered.extend(short_match);
        filtered.extend(long_match);

        self.filtered = filtered;
        crate::picker::nav_clamp(self.filtered.len(), &mut self.selected);
        self.detail_scroll = 0;
    }
}

fn build_active_entries(active: &[(String, Vec<ResolvedAction>)]) -> Vec<HelpEntry> {
    let mut entries = Vec::new();
    for (label, actions) in active {
        let Some(first) = actions.first() else {
            continue;
        };
        let def: &'static dyn ActionDef = if first.name == "SetMode" {
            &SET_MODE_DEF
        } else {
            match registry::lookup(&first.name) {
                Some(reg) => reg.def,
                None => continue,
            }
        };
        entries.push(HelpEntry {
            def,
            key_label: Some(label.clone()),
            bound_args: first.args.clone(),
        });
    }
    entries.sort_by(|a, b| {
        a.key_label
            .as_deref()
            .unwrap_or("")
            .cmp(b.key_label.as_deref().unwrap_or(""))
            .then_with(|| a.def.name().cmp(b.def.name()))
    });
    entries
}

fn build_all_entries() -> Vec<HelpEntry> {
    let mut entries: Vec<HelpEntry> = registry::all()
        .filter(|e| e.def.palette_visible())
        .map(|e| HelpEntry {
            def: e.def,
            key_label: None,
            bound_args: Vec::new(),
        })
        .collect();
    entries.sort_by(|a, b| a.def.name().cmp(b.def.name()));
    entries
}

fn arg_to_param_value(arg: &ResolvedArg) -> Option<ParamValue> {
    match &arg.value {
        Value::String(s) => Some(ParamValue::String(s.clone())),
        Value::Ident(s) => Some(ParamValue::String(s.clone())),
        Value::Number(n) => Some(ParamValue::Number(*n)),
        Value::Bool(b) => Some(ParamValue::Bool(*b)),
        _ => None,
    }
}

pub fn format_arg(arg: &ResolvedArg) -> Option<String> {
    match &arg.value {
        Value::String(s) => Some(format!("\"{s}\"")),
        Value::Ident(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_help_bindings_marks_active_by_context() {
        let (config, errors) =
            stoat_config::parse("on key { view == diff { F -> AutoReload(follow); } }");
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let keymap = Keymap::compile(&config.expect("config"));

        let context_for = |view: &str| {
            SnapshotState(HashMap::from([(
                "view".to_string(),
                StateValue::String(view.into()),
            )]))
        };

        let bindings = build_help_bindings(&keymap, &context_for("file"));
        let auto = &bindings["AutoReload"];
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].label, "F");
        assert_eq!(auto[0].actions[0].name, "AutoReload");
        assert!(
            !auto[0].predicates.is_empty(),
            "the view == diff condition is kept"
        );
        assert!(!auto[0].active, "inactive when the view is file");

        let bindings = build_help_bindings(&keymap, &context_for("diff"));
        assert!(
            bindings["AutoReload"][0].active,
            "active when the view is diff"
        );
    }
}
