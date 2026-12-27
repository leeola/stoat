//! The keymap, which turns a key press into the actions a config binds to it.
//!
//! [`Keymap::compile`] builds the bindings of a config, and [`Keymap::lookup`]
//! resolves a key event against a [`KeymapState`], whose fields the bindings'
//! predicates read, to the winning binding's actions. [`resolve_action`] builds
//! an action from a resolved binding's name and arguments.

use compact_str::CompactString;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use stoat_action::{
    Action, ParamValue,
    registry::{self, RegistryEntry},
};
use stoat_config::{
    ActionExpr, Binding, Config, EventType, Key, KeyPart, Predicate, Statement, Value,
};

/// The chord keys that [`Keymap::keys_by_action`] follows from its state, so
/// a key such as `Spc a h` reads as one path to its action.
const CHORD_DEPTH: usize = 2;

/// The labels of the keys that run each action, by action name, as
/// [`Keymap::keys_by_action`] builds them.
pub type ActionKeys = HashMap<String, Vec<String>>;

#[derive(Debug, Clone, PartialEq)]
pub enum StateValue {
    String(CompactString),
    Number(f64),
    Bool(bool),
}

pub trait KeymapState {
    fn get(&self, field: &str) -> Option<&StateValue>;
}

/// Which way a wheel notch turned, as the keymap names it.
///
/// A wheel gesture is bindable like a key, so it needs a spelling the config
/// grammar accepts and a value a lookup compares. This is that value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelDirection {
    Up,
    Down,
}

/// Which of the two mouse side buttons was pressed, as the keymap names it.
///
/// The buttons reach stoat only over the window socket, so no key code stands
/// for one. Binding them needs a value of their own, exactly as a wheel notch
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideButton {
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledKey {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
    /// A `num` binding key, matching any digit press instead of one exact key.
    ///
    /// When set, [`Self::code`] is an unused sentinel and [`Self::matches`]
    /// accepts any ASCII digit with equal modifiers. The pressed digit is
    /// recovered with [`Self::captured_digit`] so a `$num` action argument can
    /// bind it.
    pub any_digit: bool,
    /// A wheel binding, matching a mouse notch in that direction rather than
    /// any key press.
    ///
    /// When set, [`Self::code`] is an unused sentinel and [`Self::matches`]
    /// always refuses, because no [`KeyEvent`] is ever a wheel notch. Reach
    /// these through [`Keymap::lookup_wheel`] instead.
    pub wheel: Option<WheelDirection>,
    /// A side-button binding, matching a press of that mouse button rather
    /// than any key press.
    ///
    /// When set, [`Self::code`] is an unused sentinel and [`Self::matches`]
    /// always refuses, because no [`KeyEvent`] is ever a side button. Reach
    /// these through [`Keymap::lookup_side_button`] instead.
    pub side_button: Option<SideButton>,
}

impl CompiledKey {
    pub fn from_key_part(kp: &KeyPart) -> Option<Self> {
        if kp.keys.is_empty() {
            return None;
        }

        let mut modifiers = KeyModifiers::empty();
        let mut key_idx = 0;

        for (i, k) in kp.keys.iter().enumerate() {
            if i == kp.keys.len() - 1 {
                key_idx = i;
                break;
            }
            match k {
                Key::Char('C') => modifiers |= KeyModifiers::CONTROL,
                Key::Char('S') => modifiers |= KeyModifiers::SHIFT,
                Key::Char('A') => modifiers |= KeyModifiers::ALT,
                Key::Named(n) if n == "Ctrl" => modifiers |= KeyModifiers::CONTROL,
                Key::Named(n) if n == "Shift" => modifiers |= KeyModifiers::SHIFT,
                Key::Named(n) if n == "Alt" => modifiers |= KeyModifiers::ALT,
                Key::Named(n) if n == "Cmd" => modifiers |= KeyModifiers::SUPER,
                _ => {
                    key_idx = i;
                    break;
                },
            }
        }

        if let Key::Named(n) = &kp.keys[key_idx]
            && n == "num"
        {
            return Some(Self {
                code: KeyCode::Null,
                modifiers,
                any_digit: true,
                wheel: None,
                side_button: None,
            });
        }

        // Ahead of resolve_key, which has no key code to answer a pointer
        // gesture with.
        if let Key::Named(n) = &kp.keys[key_idx] {
            let wheel = match n.as_str() {
                "WheelUp" => Some(WheelDirection::Up),
                "WheelDown" => Some(WheelDirection::Down),
                _ => None,
            };
            if wheel.is_some() {
                return Some(Self {
                    code: KeyCode::Null,
                    modifiers,
                    any_digit: false,
                    wheel,
                    side_button: None,
                });
            }

            let side_button = match n.as_str() {
                "MouseBack" => Some(SideButton::Back),
                "MouseForward" => Some(SideButton::Forward),
                _ => None,
            };
            if side_button.is_some() {
                return Some(Self {
                    code: KeyCode::Null,
                    modifiers,
                    any_digit: false,
                    wheel: None,
                    side_button,
                });
            }
        }

        let code = resolve_key(&kp.keys[key_idx])?;
        Some(Self {
            code,
            modifiers,
            any_digit: false,
            wheel: None,
            side_button: None,
        })
    }

    pub fn matches(&self, event: &KeyEvent) -> bool {
        // No key event is a pointer gesture, so those bindings never win one.
        if self.wheel.is_some() || self.side_button.is_some() {
            return false;
        }
        if event.modifiers != self.modifiers {
            return false;
        }
        if self.any_digit {
            return matches!(event.code, KeyCode::Char(c) if c.is_ascii_digit());
        }
        event.code == self.code
    }

    /// The digit `event` carries when this key is the `num` placeholder.
    ///
    /// `None` for an exact key or a non-digit event, so a `$num` argument binds
    /// a value only when a placeholder actually matched a digit press.
    pub fn captured_digit(&self, event: &KeyEvent) -> Option<f64> {
        if !self.any_digit {
            return None;
        }
        match event.code {
            KeyCode::Char(c) => c.to_digit(10).map(f64::from),
            _ => None,
        }
    }

    pub fn to_key_token(&self) -> String {
        if self.any_digit {
            return self.format_with_modifiers("num");
        }
        if let Some(dir) = self.wheel {
            return self.format_with_modifiers(match dir {
                WheelDirection::Up => "wheelup",
                WheelDirection::Down => "wheeldown",
            });
        }
        if let Some(button) = self.side_button {
            return self.format_with_modifiers(match button {
                SideButton::Back => "mouseback",
                SideButton::Forward => "mouseforward",
            });
        }
        let base = match self.code {
            KeyCode::Char(' ') => "space",
            KeyCode::Char(c) => return self.format_with_modifiers(&c.to_string()),
            KeyCode::Esc => "escape",
            KeyCode::Enter => "enter",
            KeyCode::Tab => "tab",
            KeyCode::Backspace => "backspace",
            KeyCode::Delete => "delete",
            KeyCode::Up => "up",
            KeyCode::Down => "down",
            KeyCode::Left => "left",
            KeyCode::Right => "right",
            KeyCode::Home => "home",
            KeyCode::End => "end",
            KeyCode::PageUp => "pageup",
            KeyCode::PageDown => "pagedown",
            KeyCode::F(n) => return self.format_with_modifiers(&format!("f{n}")),
            _ => "?",
        };
        self.format_with_modifiers(base)
    }

    fn format_with_modifiers(&self, base: &str) -> String {
        if self.modifiers.is_empty() {
            return base.to_string();
        }
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl");
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("shift");
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("alt");
        }
        parts.push(base);
        parts.join("-")
    }

    /// The short label the help and the key hints show for this key.
    ///
    /// A super modifier shows as `Cmd` on macOS and as `C` elsewhere, which is
    /// the platform modifier the user presses for it. A key that holds both
    /// Ctrl and super off macOS shows `C` one time.
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("C".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            let label = platform_modifier_label(cfg!(target_os = "macos"));
            if !parts.iter().any(|part| part == label) {
                parts.push(label.to_string());
            }
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("S".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("A".to_string());
        }
        parts.push(match self.code {
            _ if self.any_digit => "0-9".to_string(),
            _ if self.wheel == Some(WheelDirection::Up) => "WhUp".to_string(),
            _ if self.wheel == Some(WheelDirection::Down) => "WhDn".to_string(),
            _ if self.side_button == Some(SideButton::Back) => "MBk".to_string(),
            _ if self.side_button == Some(SideButton::Forward) => "MFw".to_string(),
            KeyCode::Char(' ') => "Spc".to_string(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Esc => "Esc".to_string(),
            KeyCode::Enter => "Ret".to_string(),
            KeyCode::Tab => "Tab".to_string(),
            KeyCode::BackTab => "S-Tab".to_string(),
            KeyCode::Backspace => "Bsp".to_string(),
            KeyCode::Delete => "Del".to_string(),
            KeyCode::Up => "Up".to_string(),
            KeyCode::Down => "Dn".to_string(),
            KeyCode::Left => "Lt".to_string(),
            KeyCode::Right => "Rt".to_string(),
            KeyCode::Home => "Home".to_string(),
            KeyCode::End => "End".to_string(),
            KeyCode::PageUp => "PgUp".to_string(),
            KeyCode::PageDown => "PgDn".to_string(),
            KeyCode::Insert => "Ins".to_string(),
            KeyCode::F(n) => format!("F{n}"),
            _ => "?".to_string(),
        });
        parts.join("-")
    }
}

/// The label of the platform modifier, which a `Cmd` binding fires on.
///
/// stoatty sends each platform chord as super, Cmd on macOS and Ctrl
/// elsewhere. A `Cmd` binding therefore fires on Ctrl off macOS, and the label
/// names the key the user presses.
pub fn platform_modifier_label(macos: bool) -> &'static str {
    match macos {
        true => "Cmd",
        false => "C",
    }
}

fn resolve_key(key: &Key) -> Option<KeyCode> {
    match key {
        Key::Char(c) => Some(KeyCode::Char(*c)),
        Key::Named(name) => match name.as_str() {
            "Space" => Some(KeyCode::Char(' ')),
            "Escape" | "Esc" => Some(KeyCode::Esc),
            "Enter" | "Return" => Some(KeyCode::Enter),
            "Tab" => Some(KeyCode::Tab),
            "BackTab" => Some(KeyCode::BackTab),
            "Backspace" => Some(KeyCode::Backspace),
            "Delete" | "Del" => Some(KeyCode::Delete),
            "Up" => Some(KeyCode::Up),
            "Down" => Some(KeyCode::Down),
            "Left" => Some(KeyCode::Left),
            "Right" => Some(KeyCode::Right),
            "Home" => Some(KeyCode::Home),
            "End" => Some(KeyCode::End),
            "PageUp" => Some(KeyCode::PageUp),
            "PageDown" => Some(KeyCode::PageDown),
            "Insert" => Some(KeyCode::Insert),
            // `+`/`-` cannot be written as literal keys: `-` is the chord
            // separator in the key grammar, so both spell as named-key words
            // like `Space`/`Enter` do.
            "Plus" => Some(KeyCode::Char('+')),
            "Minus" => Some(KeyCode::Char('-')),
            s if s.starts_with('F') => s[1..].parse::<u8>().ok().map(KeyCode::F),
            _ => None,
        },
    }
}

/// Write `key` as one token of the grammar config.stcfg binds with.
///
/// The same spelling either way round, so a macro a user reads out of a
/// register looks like the keybindings they already write. `-` spells `minus`
/// because the bare character is the modifier separator, which is the call
/// [`resolve_key`] already makes for the config grammar.
pub fn key_to_token(key: KeyEvent) -> String {
    let base = match key.code {
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char('-') => "minus".to_string(),
        KeyCode::Char('+') => "plus".to_string(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Esc => "escape".to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "backtab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::Insert => "insert".to_string(),
        KeyCode::F(n) => format!("f{n}"),
        _ => return String::new(),
    };

    let mut parts = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl");
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("shift");
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("alt");
    }
    parts.push(&base);
    parts.join("-")
}

/// Read one token written by [`key_to_token`] back into a key.
///
/// `None` for anything the grammar does not spell, so a register holding text
/// that is not a macro is refused whole rather than replayed as the keys that
/// happened to parse.
pub fn token_to_key(token: &str) -> Option<KeyEvent> {
    let mut modifiers = KeyModifiers::empty();
    let mut rest = token;
    while let Some((prefix, tail)) = rest.split_once('-') {
        let modifier = match prefix {
            "ctrl" => KeyModifiers::CONTROL,
            "shift" => KeyModifiers::SHIFT,
            "alt" => KeyModifiers::ALT,
            // Not a modifier, so the split found the key's own name. `minus`
            // reaches here rather than through the bare character.
            _ => break,
        };
        if modifiers.contains(modifier) {
            return None;
        }
        modifiers |= modifier;
        rest = tail;
    }

    let code = match rest {
        "space" => KeyCode::Char(' '),
        "minus" => KeyCode::Char('-'),
        "plus" => KeyCode::Char('+'),
        "escape" => KeyCode::Esc,
        "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" => KeyCode::Backspace,
        "delete" => KeyCode::Delete,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "insert" => KeyCode::Insert,
        s if s.len() > 1 && s.starts_with('f') => KeyCode::F(s[1..].parse::<u8>().ok()?),
        s => {
            let mut chars = s.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        },
    };
    Some(KeyEvent::new(code, modifiers))
}

/// Write a whole key sequence as the text a macro register holds.
///
/// Tokens are separated by spaces because stoat spells its named keys as words,
/// so `escape` and `a` run together are one token rather than two.
pub fn macro_to_text(keys: &[KeyEvent]) -> String {
    keys.iter()
        .copied()
        .map(key_to_token)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read a macro register's text back into keys, or `None` when any token is
/// not one [`key_to_token`] writes.
pub fn macro_from_text(text: &str) -> Option<Vec<KeyEvent>> {
    text.split_whitespace().map(token_to_key).collect()
}

pub fn evaluate(predicate: &Predicate, state: &dyn KeymapState) -> bool {
    match predicate {
        Predicate::Eq(field, val) => match state.get(&field.node) {
            Some(sv) => state_value_eq(sv, &val.node),
            None => false,
        },
        Predicate::NotEq(field, val) => match state.get(&field.node) {
            Some(sv) => !state_value_eq(sv, &val.node),
            None => true,
        },
        Predicate::Gt(field, val) => state_value_cmp(state, &field.node, &val.node, |o| {
            o == std::cmp::Ordering::Greater
        }),
        Predicate::Lt(field, val) => state_value_cmp(state, &field.node, &val.node, |o| {
            o == std::cmp::Ordering::Less
        }),
        Predicate::Gte(field, val) => state_value_cmp(state, &field.node, &val.node, |o| {
            o != std::cmp::Ordering::Less
        }),
        Predicate::Lte(field, val) => state_value_cmp(state, &field.node, &val.node, |o| {
            o != std::cmp::Ordering::Greater
        }),
        Predicate::Matches(field, pattern) => match state.get(&field.node) {
            Some(StateValue::String(s)) => glob_match(&pattern.node, s),
            _ => false,
        },
        Predicate::Bool(field) => match state.get(&field.node) {
            Some(StateValue::Bool(b)) => *b,
            Some(_) => true,
            None => false,
        },
        Predicate::Not(p) => !evaluate(&p.node, state),
        Predicate::And(l, r) => evaluate(&l.node, state) && evaluate(&r.node, state),
        Predicate::Or(l, r) => evaluate(&l.node, state) || evaluate(&r.node, state),
    }
}

/// The count of leaf predicate atoms in `predicate`, the specificity a binding
/// contributes per predicate when resolving competing bindings.
///
/// An `And` sums its branches, since satisfying it requires all of them. A leaf
/// is a single atom, and an `Or` scores one because it is satisfiable by its
/// weakest branch.
///
/// A `Not` scores zero. A negation says which situations a block stays out of,
/// not which one it is for, so it must not outrank a block that names the
/// situation positively. `!modal && mode == normal` guards the editor bindings
/// against every modal while still losing to `view == commits && mode == normal`
/// on a `j` press, which is what makes the guard usable on a broad block.
fn predicate_atoms(predicate: &Predicate) -> usize {
    match predicate {
        Predicate::And(l, r) => predicate_atoms(&l.node) + predicate_atoms(&r.node),
        Predicate::Not(_) => 0,
        _ => 1,
    }
}

fn state_value_eq(sv: &StateValue, val: &Value) -> bool {
    match (sv, val) {
        (StateValue::String(s), Value::String(v)) => s == v,
        (StateValue::String(s), Value::Ident(v)) => s == v,
        (StateValue::Number(n), Value::Number(v)) => (n - v).abs() < f64::EPSILON,
        (StateValue::Bool(b), Value::Bool(v)) => b == v,
        _ => false,
    }
}

fn state_value_cmp(
    state: &dyn KeymapState,
    field: &str,
    val: &Value,
    check: impl Fn(std::cmp::Ordering) -> bool,
) -> bool {
    match (state.get(field), val) {
        (Some(StateValue::Number(n)), Value::Number(v)) => n.partial_cmp(v).is_some_and(check),
        _ => false,
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_inner(
        &pattern.chars().collect::<Vec<_>>(),
        &text.chars().collect::<Vec<_>>(),
        0,
        0,
    )
}

fn glob_match_inner(pattern: &[char], text: &[char], mut pi: usize, mut ti: usize) -> bool {
    while pi < pattern.len() {
        match pattern[pi] {
            '*' => {
                pi += 1;
                for skip in 0..=(text.len() - ti) {
                    if glob_match_inner(pattern, text, pi, ti + skip) {
                        return true;
                    }
                }
                return false;
            },
            '?' => {
                if ti >= text.len() {
                    return false;
                }
                pi += 1;
                ti += 1;
            },
            c => {
                if ti >= text.len() || text[ti] != c {
                    return false;
                }
                pi += 1;
                ti += 1;
            },
        }
    }
    ti >= text.len()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedAction {
    pub name: String,
    pub args: Vec<ResolvedArg>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArg {
    pub name: Option<String>,
    pub value: Value,
}

#[derive(Debug, Clone)]
struct CompiledBinding {
    key: CompiledKey,
    predicates: Vec<Predicate>,
    actions: Arc<[ResolvedAction]>,
    /// The short name a hint box shows for the binding, from the config's
    /// label literal.
    label: Option<String>,
}

pub struct Keymap {
    bindings: Vec<CompiledBinding>,
}

impl Keymap {
    pub fn compile(config: &Config) -> Self {
        let mut functions: HashMap<String, Vec<stoat_config::Spanned<Statement>>> = HashMap::new();
        let mut bindings = Vec::new();

        for block in &config.blocks {
            if block.node.event != EventType::Key {
                continue;
            }
            collect_functions(&block.node.statements, &mut functions);
            compile_statements(&block.node.statements, &[], &functions, &mut bindings);
        }

        Self { bindings }
    }

    /// Every compiled binding as `(key, predicates, actions)`, in source order.
    ///
    /// Help walks this to index which keys reach each action and under what
    /// conditions, rather than resolving one key against a single state.
    pub fn bindings(
        &self,
    ) -> impl Iterator<Item = (&CompiledKey, &[Predicate], &[ResolvedAction])> {
        self.bindings.iter().map(|binding| {
            (
                &binding.key,
                binding.predicates.as_slice(),
                &*binding.actions,
            )
        })
    }

    /// Compile `config` and collect warnings for `SetMode` targets no binding
    /// block selects on.
    ///
    /// A mode name is a free ident, so a typo in a `SetMode(mode)` action leaves
    /// the keymap with no way back out of that mode. Each target that no
    /// `mode ==`/`mode !=` predicate mentions is warned, except `normal` and
    /// `insert`, which have hard-coded behavior and stay reachable without a
    /// binding block.
    pub fn compile_with_warnings(config: &Config) -> (Self, Vec<String>) {
        let keymap = Self::compile(config);

        let mut set_mode_targets: HashSet<String> = HashSet::new();
        let mut selected_modes: HashSet<String> = HashSet::new();
        for binding in &keymap.bindings {
            for action in binding.actions.iter() {
                if action.name == "SetMode"
                    && let Some(target) = action.args.first().and_then(|a| value_str(&a.value))
                {
                    set_mode_targets.insert(target.to_string());
                }
            }
            for predicate in &binding.predicates {
                collect_mode_targets(predicate, &mut selected_modes);
            }
        }

        let mut warnings: Vec<String> = set_mode_targets
            .into_iter()
            .filter(|target| target != "normal" && target != "insert")
            .filter(|target| !selected_modes.contains(target))
            .map(|target| format!("SetMode target `{target}` matches no `mode ==` binding block"))
            .collect();
        warnings.sort();

        (keymap, warnings)
    }

    /// Compile a keymap where `user`'s bindings rank ahead of `default`'s.
    ///
    /// A user config states the keys that user cares about, not a replacement
    /// for every key stoat ships. Layering keeps the shipped binding for every
    /// key the user never mentions, so a config written against an older
    /// release still leaves the rest of the editor working.
    ///
    /// A user binding whose action name no registered action answers to is
    /// dropped rather than layered. Such a binding otherwise wins its key and
    /// holds it dead, which is the failure layering exists to end. The
    /// `default` binding for that key takes over instead.
    ///
    /// A `default` binding is dropped when a surviving user binding claims the
    /// same key under the same predicates. The lookup never reaches it, and
    /// [`Self::bindings`] must not offer help for a binding nothing triggers.
    /// Predicates compare by what they say, so a user's `mode == "normal"`
    /// block shadows the shipped `mode == normal` one.
    pub fn layered(user: Keymap, default: Keymap) -> Self {
        let mut bindings: Vec<CompiledBinding> = user
            .bindings
            .into_iter()
            .filter(|binding| {
                !binding
                    .actions
                    .iter()
                    .any(|action| is_unknown_action(&action.name))
            })
            .collect();

        let from_user = bindings.len();
        for binding in default.bindings {
            let shadowed = bindings[..from_user].iter().any(|kept| {
                kept.key == binding.key
                    && kept.predicates.len() == binding.predicates.len()
                    && kept
                        .predicates
                        .iter()
                        .zip(&binding.predicates)
                        .all(|(a, b)| a.same_guard(b))
            });
            if !shadowed {
                bindings.push(binding);
            }
        }

        Self { bindings }
    }

    /// The bound action names no registered action answers to, sorted.
    ///
    /// A binding whose action name the registry does not know is a dead key:
    /// the press resolves to nothing and the editor does not move. Renaming an
    /// action leaves every user config that still names the old verb in that
    /// state, so the keymap has to be able to say which names those are.
    ///
    /// Names are deduped, because one stale verb bound from six keys is one
    /// thing for the user to fix, not six.
    pub fn unknown_actions(&self) -> Vec<String> {
        let mut unknown: HashSet<String> = HashSet::new();
        for binding in &self.bindings {
            for action in binding.actions.iter() {
                if is_unknown_action(&action.name) {
                    unknown.insert(action.name.clone());
                }
            }
        }

        let mut unknown: Vec<String> = unknown.into_iter().collect();
        unknown.sort();
        unknown
    }

    pub fn lookup(
        &self,
        state: &dyn KeymapState,
        event: &KeyEvent,
    ) -> Option<Arc<[ResolvedAction]>> {
        self.lookup_with_capture(state, event)
            .map(|(actions, _)| actions)
    }

    /// Resolve `event` against `state` to the winning binding's actions and the
    /// digit it captured, if the winning key is a `num` placeholder.
    ///
    /// Bindings rank by predicate specificity first. A `!` guard adds none, per
    /// [`predicate_atoms`], so a block guarded against a state ties one that
    /// never mentions it. On a tie an exact key beats a placeholder, so `3 ->
    /// ...` overrides `num -> ...` for the `3` press, and equally-ranked matches
    /// keep source order.
    ///
    /// The captured digit is `Some` only when the winning key is the placeholder,
    /// so a `$num` argument binds a value exactly when a placeholder matched.
    pub fn lookup_with_capture(
        &self,
        state: &dyn KeymapState,
        event: &KeyEvent,
    ) -> Option<(Arc<[ResolvedAction]>, Option<f64>)> {
        self.best_binding(state, event, |_| true)
            .map(|binding| (binding.actions.clone(), binding.key.captured_digit(event)))
    }

    /// Resolve `event` among only the bindings that compare `scope_field` equal
    /// to `scope_value`.
    ///
    /// The ranking and the captured digit are those of
    /// [`Self::lookup_with_capture`]. A binding outside the scope is no
    /// candidate, however specific it is, so a broader binding with more atoms
    /// never hides a scoped one. A negated compare claims no scope.
    pub fn lookup_scoped(
        &self,
        state: &dyn KeymapState,
        event: &KeyEvent,
        scope_field: &str,
        scope_value: &str,
    ) -> Option<(Arc<[ResolvedAction]>, Option<f64>)> {
        self.best_binding(state, event, |binding| {
            binding
                .predicates
                .iter()
                .any(|p| predicate_eq_matches(p, scope_field, scope_value))
        })
        .map(|binding| (binding.actions.clone(), binding.key.captured_digit(event)))
    }

    /// Resolve a wheel notch in `dir` held with `modifiers` against `state` to
    /// the winning binding's actions.
    ///
    /// Ranks by predicate specificity exactly as a key press does, so a
    /// `view == diff` wheel binding beats a bare `mode == normal` one and an
    /// equally specific pair keeps source order. `None` when nothing in
    /// `state` binds that notch, which is the caller's signal to scroll.
    pub fn lookup_wheel(
        &self,
        state: &dyn KeymapState,
        dir: WheelDirection,
        modifiers: KeyModifiers,
    ) -> Option<Arc<[ResolvedAction]>> {
        let mut best: Option<(usize, &CompiledBinding)> = None;
        for binding in &self.bindings {
            if binding.key.wheel != Some(dir) || binding.key.modifiers != modifiers {
                continue;
            }
            if !binding.predicates.iter().all(|p| evaluate(p, state)) {
                continue;
            }
            let score: usize = binding.predicates.iter().map(predicate_atoms).sum();
            // Strict `>` keeps the earliest binding on a tie, matching how a
            // key press resolves equally specific matches.
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, binding));
            }
        }
        best.map(|(_, binding)| binding.actions.clone())
    }

    /// Resolve a press of side `button` held with `modifiers` against `state`
    /// to the winning binding's actions.
    ///
    /// Ranks by predicate specificity exactly as a key press does, so a
    /// `mode == space_goto` binding beats a bare `mode == normal` one and an
    /// equally specific pair keeps source order. `None` when nothing in
    /// `state` binds that button, which is the caller's signal to walk the
    /// jumplist.
    pub fn lookup_side_button(
        &self,
        state: &dyn KeymapState,
        button: SideButton,
        modifiers: KeyModifiers,
    ) -> Option<Arc<[ResolvedAction]>> {
        let mut best: Option<(usize, &CompiledBinding)> = None;
        for binding in &self.bindings {
            if binding.key.side_button != Some(button) || binding.key.modifiers != modifiers {
                continue;
            }
            if !binding.predicates.iter().all(|p| evaluate(p, state)) {
                continue;
            }
            let score: usize = binding.predicates.iter().map(predicate_atoms).sum();
            // Strict `>` keeps the earliest binding on a tie, matching how a
            // key press resolves equally specific matches.
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, binding));
            }
        }
        best.map(|(_, binding)| binding.actions.clone())
    }

    /// The binding a press of `event` reaches in `state`, among the bindings
    /// `accept` admits.
    ///
    /// Bindings rank by predicate specificity, then an exact key above a `num`
    /// placeholder, then source order. A binding `accept` refuses is no
    /// candidate, so it never outranks one that `accept` admits.
    fn best_binding(
        &self,
        state: &dyn KeymapState,
        event: &KeyEvent,
        accept: impl Fn(&CompiledBinding) -> bool,
    ) -> Option<&CompiledBinding> {
        let mut best: Option<((usize, bool), &CompiledBinding)> = None;
        for binding in &self.bindings {
            if !binding.key.matches(event) {
                continue;
            }
            if !accept(binding) {
                continue;
            }
            if !binding.predicates.iter().all(|p| evaluate(p, state)) {
                continue;
            }
            let score: usize = binding.predicates.iter().map(predicate_atoms).sum();
            // Rank exact keys above placeholders at equal specificity. Strict `>`
            // then keeps the earliest binding on a full tie, so equally specific
            // matches still resolve in source order.
            let rank = (score, !binding.key.any_digit);
            if best.is_none_or(|(best_rank, _)| rank > best_rank) {
                best = Some((rank, binding));
            }
        }
        best.map(|(_, binding)| binding)
    }

    /// The binding a press reaches in `state`, for each key bound there, in
    /// the order those bindings appear in the config.
    ///
    /// A key bound under two guards that both match resolves to one binding,
    /// and only that one ever runs. Ranked as a press ranks it: the most
    /// specific guard, then source order, which puts a user config's layer
    /// ahead of the shipped one. A listing follows the winner's own place in
    /// the config, since that is where its block reads.
    fn effective_bindings(&self, state: &dyn KeymapState) -> Vec<&CompiledBinding> {
        let mut reached: Vec<(usize, usize, &CompiledBinding)> = Vec::new();
        for (at, binding) in self.bindings.iter().enumerate() {
            if !binding.predicates.iter().all(|p| evaluate(p, state)) {
                continue;
            }

            let score: usize = binding.predicates.iter().map(predicate_atoms).sum();
            match reached
                .iter_mut()
                .find(|(_, _, kept)| kept.key == binding.key)
            {
                // Strict `>` keeps the earliest binding on a tie, matching how
                // a key press resolves equally specific matches.
                Some(kept) if score > kept.0 => *kept = (score, at, binding),
                Some(_) => {},
                None => reached.push((score, at, binding)),
            }
        }

        reached.sort_by_key(|(_, at, _)| *at);
        reached.into_iter().map(|(_, _, binding)| binding).collect()
    }

    /// Returns `(key, actions)` for every key a press reaches in `state`.
    ///
    /// A binding another one outranks is left out. Help that lists it offers a
    /// key that does nothing.
    pub fn active_keys(&self, state: &dyn KeymapState) -> Vec<(&CompiledKey, &[ResolvedAction])> {
        self.effective_bindings(state)
            .into_iter()
            .map(|binding| (&binding.key, binding.actions.as_ref()))
            .collect()
    }

    /// Returns the label of the keys that run the action `name` from `state`.
    ///
    /// A key bound to `name` in `state` answers alone. Otherwise a chord
    /// answers. A chord is a key whose only action enters another mode, then a
    /// key in that mode that runs `name`, such as `gd`. The search goes one
    /// chord deep. The chord's mode replaces only the state's `mode`, so a
    /// guard on any other field still applies inside the chord.
    ///
    /// Among the keys a press reaches, as [`Self::active_keys`] lists them,
    /// the first in config order wins. A wheel notch or a side button is not a
    /// key, so neither answers. `None` when no key reaches the action.
    pub fn key_for_action(&self, state: &dyn KeymapState, name: &str) -> Option<String> {
        let is_key = |binding: &CompiledBinding| {
            binding.key.wheel.is_none() && binding.key.side_button.is_none()
        };
        let runs = |binding: &CompiledBinding| {
            is_key(binding) && binding.actions.iter().any(|action| action.name == name)
        };

        let reached = self.effective_bindings(state);
        if let Some(binding) = reached.iter().find(|binding| runs(binding)) {
            return Some(binding.key.display_label());
        }

        reached
            .iter()
            .filter(|enter| is_key(enter))
            .find_map(|enter| {
                let mode = chord_mode(enter)?;
                let inside = ChordState {
                    under: state,
                    mode: StateValue::String(mode.into()),
                };
                let binding = self
                    .effective_bindings(&inside)
                    .into_iter()
                    .find(|binding| runs(binding))?;
                Some(chord_label(
                    &enter.key.display_label(),
                    &binding.key.display_label(),
                ))
            })
    }

    /// The labels of every key that runs each action from `state`, by action
    /// name.
    ///
    /// A key a press reaches in `state` gives its label to each action it
    /// runs. A chord key, whose only action enters a mode, opens that mode,
    /// and each key inside gives the chord's label joined to its own, as `gd`
    /// or `Spc a h` read. The search follows [`CHORD_DEPTH`] chord keys and
    /// opens each mode one time. It runs breadth first, so an action lists its
    /// direct keys before its chords, and each level keeps config order. A
    /// label enters an action's list one time.
    ///
    /// `SetMode` and `SetVar` name no action, and a wheel notch or a side
    /// button is not a key, so neither enters the index. A caller builds the
    /// index one time and reads every action from it, where
    /// [`Self::key_for_action`] answers one action with one key.
    pub fn keys_by_action(&self, state: &dyn KeymapState) -> ActionKeys {
        let mut keys = ActionKeys::new();
        let mut opened: HashSet<CompactString> = match state.get("mode") {
            Some(StateValue::String(mode)) => HashSet::from([mode.clone()]),
            _ => HashSet::new(),
        };

        let mut level: Vec<(String, Option<CompactString>)> = vec![(String::new(), None)];
        for depth in 0..=CHORD_DEPTH {
            let mut next = Vec::new();
            for (prefix, mode) in level {
                let inside = mode.map(|mode| ChordState {
                    under: state,
                    mode: StateValue::String(mode),
                });
                let at: &dyn KeymapState = match &inside {
                    Some(inside) => inside,
                    None => state,
                };

                for binding in self.effective_bindings(at) {
                    if binding.key.wheel.is_some() || binding.key.side_button.is_some() {
                        continue;
                    }
                    let label = match prefix.is_empty() {
                        true => binding.key.display_label(),
                        false => chord_label(&prefix, &binding.key.display_label()),
                    };

                    if let Some(mode) = chord_mode(binding) {
                        if depth < CHORD_DEPTH && opened.insert(mode.into()) {
                            next.push((label, Some(mode.into())));
                        }
                        continue;
                    }
                    for action in binding.actions.iter() {
                        if matches!(action.name.as_str(), "SetMode" | "SetVar") {
                            continue;
                        }
                        let labels = keys.entry(action.name.clone()).or_default();
                        if !labels.contains(&label) {
                            labels.push(label.clone());
                        }
                    }
                }
            }
            level = next;
        }
        keys
    }

    /// Returns `(key_label, actions)` for every key a press reaches in
    /// `state`. Uses the same evaluator and ranking as [`Keymap::lookup`].
    pub fn active_bindings(&self, state: &dyn KeymapState) -> Vec<(String, &[ResolvedAction])> {
        self.effective_bindings(state)
            .into_iter()
            .map(|binding| (binding.key.display_label(), binding.actions.as_ref()))
            .collect()
    }

    /// Returns `(key_label, actions, label)` for the active bindings scoped to
    /// `scope_field == scope_value`. A binding qualifies when at least one of
    /// its predicates compares `scope_field` equal to `scope_value`. `label`
    /// is the config's short name for the binding, if it gives one.
    ///
    /// Used to surface only the keybinds specific to one open modal (e.g.
    /// `modal == help`) in hint popups. The equality test excludes both the
    /// broader mode-level bindings and the generic `modal`-truthy bindings that
    /// also match while a modal is open, so the popup lists only that modal's
    /// own keys.
    ///
    /// A key that a binding outside the scope outranks is left out as well.
    /// The popup otherwise promises this modal's action for a press that runs
    /// another one.
    ///
    /// A wheel binding is left out, because every box this feeds affords a key
    /// press, which a notch is not.
    pub fn scoped_bindings(
        &self,
        state: &dyn KeymapState,
        scope_field: &str,
        scope_value: &str,
    ) -> Vec<(String, &[ResolvedAction], Option<&str>)> {
        self.effective_bindings(state)
            .into_iter()
            .filter(|binding| {
                binding
                    .predicates
                    .iter()
                    .any(|p| predicate_eq_matches(p, scope_field, scope_value))
            })
            .filter(|binding| binding.key.wheel.is_none())
            .map(|binding| {
                (
                    binding.key.display_label(),
                    binding.actions.as_ref(),
                    binding.label.as_deref(),
                )
            })
            .collect()
    }

    /// Returns `(key_label, actions, label)` for the active bindings that need
    /// the truthy field `field`, with each binding's short name if the config
    /// gives one.
    ///
    /// A binding qualifies when one of its predicates names `field` as a bare
    /// atom joined with `&&`, such as `blame` in `mode == normal && blame`. The
    /// Blame Card lists these as the keys that act on its line, so a key that a
    /// config binds there shows on the card too.
    ///
    /// A wheel binding is left out, because the card affords a key press, which
    /// a notch is not.
    pub fn flag_bindings(
        &self,
        state: &dyn KeymapState,
        field: &str,
    ) -> Vec<(String, &[ResolvedAction], Option<&str>)> {
        self.effective_bindings(state)
            .into_iter()
            .filter(|binding| {
                binding
                    .predicates
                    .iter()
                    .any(|p| predicate_has_flag(p, field))
            })
            .filter(|binding| binding.key.wheel.is_none())
            .map(|binding| {
                (
                    binding.key.display_label(),
                    binding.actions.as_ref(),
                    binding.label.as_deref(),
                )
            })
            .collect()
    }

    /// Returns `(key, actions, label)` for the chord entries and the context
    /// keys a press reaches in `state`, with each binding's short name if the
    /// config gives one.
    ///
    /// This is the hint list for a primary mode, where [`Self::active_keys`]
    /// lists the whole editor keymap. A chord entry runs `SetMode` into a mode
    /// outside `primary_modes`. A context key has a guard that names a field
    /// other than `mode`, such as a view, a symbol kind, or a flag.
    ///
    /// A negated guard such as `!modal` does not count, because it keeps a key
    /// out of a state and claims no scope of its own. In a chord mode, use
    /// [`Self::active_keys`], because the chord is the list.
    pub fn context_bindings(
        &self,
        state: &dyn KeymapState,
        primary_modes: &[&str],
    ) -> Vec<(&CompiledKey, &[ResolvedAction], Option<&str>)> {
        self.effective_bindings(state)
            .into_iter()
            .filter(|binding| {
                let scoped = binding
                    .predicates
                    .iter()
                    .any(|p| predicate_names_other_field(p, "mode"));
                let enters_chord = binding.actions.iter().any(|action| {
                    action.name == "SetMode"
                        && action
                            .args
                            .first()
                            .and_then(|arg| value_str(&arg.value))
                            .is_some_and(|mode| !primary_modes.contains(&mode))
                });
                scoped || enters_chord
            })
            .map(|binding| {
                (
                    &binding.key,
                    binding.actions.as_ref(),
                    binding.label.as_deref(),
                )
            })
            .collect()
    }
}

/// A state inside a chord, which [`Keymap::key_for_action`] and
/// [`Keymap::keys_by_action`] read the chord's keys against.
///
/// It answers `mode` with the chord's mode and every other field from the
/// state under it. A chord key then reads as bound exactly when a press
/// inside the chord reaches it.
struct ChordState<'a> {
    under: &'a dyn KeymapState,
    mode: StateValue,
}

impl KeymapState for ChordState<'_> {
    fn get(&self, field: &str) -> Option<&StateValue> {
        match field {
            "mode" => Some(&self.mode),
            _ => self.under.get(field),
        }
    }
}

/// Reports whether `name` is an action name nothing will run.
///
/// `SetMode` and `SetVar` are known despite being absent from the registry:
/// the dispatch loop intercepts both by name before any registry lookup
/// happens, so they are bindable and the registry never carries them.
///
/// Free rather than a method, because a caller that already holds one action
/// name needs the same answer with no [`Keymap`] in hand.
pub fn is_unknown_action(name: &str) -> bool {
    !matches!(name, "SetMode" | "SetVar") && registry::lookup(name).is_none()
}

fn predicate_eq_matches(pred: &Predicate, field: &str, value: &str) -> bool {
    match pred {
        Predicate::Eq(f, v) => f.node == field && value_str(&v.node) == Some(value),
        Predicate::And(l, r) | Predicate::Or(l, r) => {
            predicate_eq_matches(&l.node, field, value)
                || predicate_eq_matches(&r.node, field, value)
        },
        // A negated scope equality is not a scope claim, so `Not` is not walked.
        Predicate::Not(_) => false,
        _ => false,
    }
}

/// Whether `pred` needs the truthy field `field`, as a bare atom it joins
/// with `&&`.
///
/// `Or` and `Not` are not walked, since a guard of `field || x` or `!field`
/// holds without the field.
fn predicate_has_flag(pred: &Predicate, field: &str) -> bool {
    match pred {
        Predicate::Bool(f) => f.node == field,
        Predicate::And(l, r) => {
            predicate_has_flag(&l.node, field) || predicate_has_flag(&r.node, field)
        },
        _ => false,
    }
}

/// Whether `pred` holds an atom on a field other than `field` outside any `!`.
///
/// `Not` is not walked, for the reason [`predicate_eq_matches`] gives: a
/// negated atom is not a scope claim.
fn predicate_names_other_field(pred: &Predicate, field: &str) -> bool {
    match pred {
        Predicate::Eq(f, _)
        | Predicate::NotEq(f, _)
        | Predicate::Gt(f, _)
        | Predicate::Lt(f, _)
        | Predicate::Gte(f, _)
        | Predicate::Lte(f, _)
        | Predicate::Matches(f, _)
        | Predicate::Bool(f) => f.node != field,
        Predicate::And(l, r) | Predicate::Or(l, r) => {
            predicate_names_other_field(&l.node, field)
                || predicate_names_other_field(&r.node, field)
        },
        Predicate::Not(_) => false,
    }
}

/// The string a `String` or bare `Ident` config value carries, if any.
fn value_str(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) | Value::Ident(s) => Some(s),
        _ => None,
    }
}

/// The mode `binding` enters, when entering it is the binding's only action.
///
/// A key that does more than switch modes is no chord key. Its other actions
/// run on the way in, so a label that names it promises a press that edits.
fn chord_mode(binding: &CompiledBinding) -> Option<&str> {
    let [action] = &*binding.actions else {
        return None;
    };
    if action.name != "SetMode" {
        return None;
    }
    action.args.first().and_then(|arg| value_str(&arg.value))
}

/// The label of a chord, from the key that enters its mode and the key
/// inside it.
///
/// Two one-character labels read as one word, such as `gd`. A longer label
/// keeps a space beside it, so `C-w v` reads as two presses.
fn chord_label(enter: &str, inside: &str) -> String {
    match enter.chars().count() == 1 && inside.chars().count() == 1 {
        true => format!("{enter}{inside}"),
        false => format!("{enter} {inside}"),
    }
}

/// Collect the mode names any `mode ==`/`mode !=` predicate selects on, walking
/// through `And`/`Or`.
fn collect_mode_targets(predicate: &Predicate, out: &mut HashSet<String>) {
    match predicate {
        Predicate::Eq(field, val) | Predicate::NotEq(field, val) => {
            if field.node == "mode"
                && let Some(target) = value_str(&val.node)
            {
                out.insert(target.to_string());
            }
        },
        Predicate::And(l, r) | Predicate::Or(l, r) => {
            collect_mode_targets(&l.node, out);
            collect_mode_targets(&r.node, out);
        },
        // `!(mode == foo)` still targets foo, so it is registered to avoid a
        // spurious unknown-mode warning for a mode the config does reference.
        Predicate::Not(p) => collect_mode_targets(&p.node, out),
        _ => {},
    }
}

fn collect_functions(
    stmts: &[stoat_config::Spanned<Statement>],
    functions: &mut HashMap<String, Vec<stoat_config::Spanned<Statement>>>,
) {
    for stmt in stmts {
        if let Statement::FnDecl(decl) = &stmt.node {
            functions.insert(decl.name.node.clone(), decl.body.clone());
        }
    }
}

fn compile_statements(
    stmts: &[stoat_config::Spanned<Statement>],
    parent_predicates: &[Predicate],
    functions: &HashMap<String, Vec<stoat_config::Spanned<Statement>>>,
    out: &mut Vec<CompiledBinding>,
) {
    for stmt in stmts {
        match &stmt.node {
            Statement::Binding(binding) => {
                compile_binding(binding, parent_predicates, out);
            },
            Statement::PredicateBlock(block) => {
                let mut preds = parent_predicates.to_vec();
                preds.push(block.predicate.node.clone());
                compile_statements(&block.body, &preds, functions, out);
            },
            Statement::FnCall(name) => {
                if let Some(body) = functions.get(&name.node) {
                    compile_statements(body, parent_predicates, functions, out);
                }
            },
            Statement::FnDecl(_) | Statement::Setting(_) | Statement::Let(_) => {},
        }
    }
}

fn compile_binding(binding: &Binding, predicates: &[Predicate], out: &mut Vec<CompiledBinding>) {
    let Some(key) = CompiledKey::from_key_part(&binding.key.node) else {
        return;
    };

    let actions = match &binding.action.node {
        ActionExpr::Single(action) => vec![resolve_config_action(action)],
        ActionExpr::Sequence(actions) => actions
            .iter()
            .map(|a| resolve_config_action(&a.node))
            .collect(),
    };

    out.push(CompiledBinding {
        key,
        predicates: predicates.to_vec(),
        actions: actions.into(),
        label: binding.label.as_ref().map(|label| label.node.clone()),
    });
}

pub fn resolve_config_action(action: &stoat_config::Action) -> ResolvedAction {
    let args = action
        .args
        .iter()
        .map(|a| match &a.node {
            stoat_config::Arg::Positional(val) => ResolvedArg {
                name: None,
                value: val.node.clone(),
            },
            stoat_config::Arg::Named { name, value } => ResolvedArg {
                name: Some(name.node.clone()),
                value: value.node.clone(),
            },
        })
        .collect();

    ResolvedAction {
        name: action.name.clone(),
        args,
    }
}

/// Build the action `name` with `args`, or `None` if unknown or an argument
/// cannot be converted.
///
/// `captured` is the digit a `num` placeholder key matched this press, the value
/// a `$num` argument resolves to. It is `None` for every non-placeholder
/// binding, so a `$num` argument there has no value and drops the action.
pub fn resolve_action(
    name: &str,
    args: &[ResolvedArg],
    captured: Option<f64>,
) -> Option<Box<dyn Action>> {
    let entry = registry::lookup(name)?;
    match build_action(entry, args, captured) {
        Ok(action) => Some(action),
        Err(reason) => {
            tracing::warn!(target: "stoat::keymap", "action `{name}`: {reason}");
            None
        },
    }
}

/// Build `entry`'s action from `args`, or say which argument does not fit.
pub fn build_action(
    entry: &RegistryEntry,
    args: &[ResolvedArg],
    captured: Option<f64>,
) -> Result<Box<dyn Action>, String> {
    let params = args
        .iter()
        .map(|arg| {
            arg_to_param_value(arg, captured)
                .ok_or_else(|| format!("cannot convert arg {:?}", arg.value))
        })
        .collect::<Result<Vec<_>, _>>()?;
    (entry.create)(&params).map_err(|error| error.to_string())
}

fn arg_to_param_value(arg: &ResolvedArg, captured: Option<f64>) -> Option<ParamValue> {
    match &arg.value {
        Value::String(s) => Some(ParamValue::String(s.clone())),
        Value::Ident(s) => Some(ParamValue::String(s.clone())),
        Value::Number(n) => Some(ParamValue::Number(*n)),
        Value::Bool(b) => Some(ParamValue::Bool(*b)),
        Value::StateRef(name) if name == "num" => captured.map(ParamValue::Number),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use stoat_config::{
        LineNumbers, MouseCapturePolicy, RepeatButton, Settings, TabBarMode, WrapMode,
    };

    /// The shipped config, read by path because `stoat` embeds it above this crate.
    const DEFAULT_KEYMAP: &str = include_str!("../../config.stcfg");

    #[derive(Clone, Debug)]
    struct TestState {
        values: HashMap<String, StateValue>,
    }

    impl TestState {
        fn new() -> Self {
            Self {
                values: HashMap::new(),
            }
        }

        fn set(mut self, key: &str, val: StateValue) -> Self {
            self.values.insert(key.to_string(), val);
            self
        }

        /// A state in `mode` with the workspace root inside a git repository,
        /// where the default config binds its git arms.
        fn in_repo(mode: &str) -> Self {
            Self::new()
                .set("mode", StateValue::String(mode.into()))
                .set("git", StateValue::Bool(true))
        }

        /// A state in `mode` with a walkthrough tour open, where the default
        /// config binds `space W` and the tour's arms.
        fn on_tour(mode: &str) -> Self {
            Self::new()
                .set("mode", StateValue::String(mode.into()))
                .set("walkthrough", StateValue::Bool(true))
        }

        /// A state in `mode` over two split panes, where the default config
        /// binds the pane layout arms.
        fn split(mode: &str) -> Self {
            Self::new()
                .set("mode", StateValue::String(mode.into()))
                .set("panes", StateValue::Number(2.0))
        }

        /// A state in `mode` with `tabs` tabs and one to toggle back to, where
        /// the default config binds the tab step, close, and toggle arms.
        fn with_tabs(mode: &str, tabs: f64) -> Self {
            Self::new()
                .set("mode", StateValue::String(mode.into()))
                .set("tabs", StateValue::Number(tabs))
                .set("prev_tab", StateValue::Bool(true))
        }
    }

    impl KeymapState for TestState {
        fn get(&self, field: &str) -> Option<&StateValue> {
            self.values.get(field)
        }
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn parse_config(src: &str) -> Config {
        let (config, errors) = stoat_config::parse(src);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        config.expect("expected config")
    }

    /// Each action's name with its argument values, so a test compares a
    /// binding's whole action list at once.
    fn action_calls(actions: &[ResolvedAction]) -> Vec<(String, Vec<Value>)> {
        actions
            .iter()
            .map(|action| {
                let args = action.args.iter().map(|arg| arg.value.clone()).collect();
                (action.name.clone(), args)
            })
            .collect()
    }

    #[test]
    fn compile_simple_char() {
        let kp = KeyPart {
            keys: vec![Key::Char('h')],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("should compile");
        assert_eq!(ck.code, KeyCode::Char('h'));
        assert_eq!(ck.modifiers, KeyModifiers::NONE);
    }

    #[test]
    fn compile_ctrl_modifier() {
        let kp = KeyPart {
            keys: vec![Key::Char('C'), Key::Char('s')],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("should compile");
        assert_eq!(ck.code, KeyCode::Char('s'));
        assert_eq!(ck.modifiers, KeyModifiers::CONTROL);
    }

    #[test]
    fn compile_shift_modifier() {
        let kp = KeyPart {
            keys: vec![Key::Char('S'), Key::Named("Tab".into())],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("should compile");
        assert_eq!(ck.code, KeyCode::Tab);
        assert_eq!(ck.modifiers, KeyModifiers::SHIFT);
    }

    #[test]
    fn compile_named_keys() {
        for (name, expected) in [
            ("Space", KeyCode::Char(' ')),
            ("Escape", KeyCode::Esc),
            ("Enter", KeyCode::Enter),
            ("Tab", KeyCode::Tab),
            ("F1", KeyCode::F(1)),
            ("F12", KeyCode::F(12)),
        ] {
            let kp = KeyPart {
                keys: vec![Key::Named(name.into())],
            };
            let ck = CompiledKey::from_key_part(&kp).expect("should compile");
            assert_eq!(ck.code, expected, "failed for {name}");
        }
    }

    /// Every key a macro records has to come back the same key, or a replay
    /// runs something other than what was recorded.
    ///
    /// The awkward ones are the characters the grammar spells as words. `-` is
    /// the modifier separator, and a space separates tokens rather than being
    /// one.
    #[test]
    fn every_key_round_trips_through_its_token() {
        let named = [
            KeyCode::Char(' '),
            KeyCode::Char('-'),
            KeyCode::Char('+'),
            KeyCode::Esc,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Insert,
            KeyCode::F(1),
            KeyCode::F(12),
        ];
        let plain = "aZ0.<>/\\\"'".chars().map(KeyCode::Char);

        let every_modifier = [
            KeyModifiers::NONE,
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
        ];

        for code in named.into_iter().chain(plain) {
            for modifiers in every_modifier {
                let key = KeyEvent::new(code, modifiers);
                let token = key_to_token(key);
                assert_eq!(
                    token_to_key(&token),
                    Some(key),
                    "{token:?} did not come back as {code:?} with {modifiers:?}",
                );
            }
        }
    }

    /// A register holding something other than a macro is refused whole, so a
    /// replay never runs the subset of a sentence that happens to parse.
    #[test]
    fn text_that_is_not_a_macro_parses_to_nothing() {
        for text in ["hello there", "ctrl-", "-a", "ctrl-ctrl-a", "fx", "<>"] {
            assert_eq!(macro_from_text(text), None, "{text:?} is not a macro");
        }
        assert_eq!(
            macro_from_text("f"),
            Some(vec![KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)]),
            "a lone f is the letter, not a truncated function key",
        );
    }

    /// Whitespace separates tokens, so a sequence survives its own named keys
    /// sitting next to plain characters.
    #[test]
    fn a_key_sequence_round_trips_as_register_text() {
        let keys = vec![
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        ];
        let text = macro_to_text(&keys);
        assert_eq!(text, "c w x escape ctrl-a space");
        assert_eq!(macro_from_text(&text), Some(keys));
    }

    #[test]
    fn compile_uppercase_char() {
        let kp = KeyPart {
            keys: vec![Key::Char('G')],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("should compile");
        assert_eq!(ck.code, KeyCode::Char('G'));
        assert_eq!(ck.modifiers, KeyModifiers::NONE);
    }

    #[test]
    fn a_wheel_binding_compiles_to_a_direction_and_never_matches_a_key() {
        let config =
            parse_config("on key { mode == normal { Alt-WheelDown -> GotoNextChange(); } }");
        let keymap = Keymap::compile(&config);
        let key = &keymap.bindings[0].key;

        assert_eq!(
            (key.wheel, key.modifiers, key.any_digit),
            (Some(WheelDirection::Down), KeyModifiers::ALT, false),
            "Alt-WheelDown compiles to a down wheel held with alt"
        );
        assert!(
            !key.matches(&key_event(KeyCode::Null, KeyModifiers::ALT))
                && !key.matches(&key_event(KeyCode::Char('j'), KeyModifiers::ALT)),
            "no key press ever wins a wheel binding"
        );
    }

    #[test]
    fn a_side_button_binding_compiles_to_a_button_and_never_matches_a_key() {
        let config = parse_config("on key { mode == normal { MouseBack -> GotoPrevChange(); } }");
        let keymap = Keymap::compile(&config);
        let key = &keymap.bindings[0].key;

        assert_eq!(
            (key.side_button, key.wheel, key.modifiers, key.any_digit),
            (Some(SideButton::Back), None, KeyModifiers::NONE, false),
            "MouseBack compiles to an unmodified back button"
        );
        assert!(
            !key.matches(&key_event(KeyCode::Null, KeyModifiers::NONE))
                && !key.matches(&key_event(KeyCode::Char('p'), KeyModifiers::NONE)),
            "no key press ever wins a side-button binding"
        );
    }

    #[test]
    fn a_shifted_side_button_resolves_apart_from_the_plain_one() {
        let config = parse_config(
            "on key { mode == normal { MouseBack -> GotoNextChange(); \
             S-MouseBack -> GotoNextGitChange(); } }",
        );
        let keymap = Keymap::compile(&config);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));
        let back = |modifiers| {
            action_names(keymap.lookup_side_button(&normal, SideButton::Back, modifiers))
        };

        assert_eq!(
            [
                back(KeyModifiers::NONE),
                back(KeyModifiers::SHIFT),
                back(KeyModifiers::ALT),
            ],
            [only("GotoNextChange"), only("GotoNextGitChange"), None],
            "each press takes the binding of its own modifiers, and alt binds none",
        );
    }

    #[test]
    fn lookup_wheel_resolves_a_bound_notch_and_ignores_the_rest() {
        let config =
            parse_config("on key { mode == normal { Alt-WheelDown -> GotoNextChange(); } }");
        let keymap = Keymap::compile(&config);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));

        let hit = keymap
            .lookup_wheel(&normal, WheelDirection::Down, KeyModifiers::ALT)
            .expect("the bound notch resolves");
        assert_eq!(hit[0].name, "GotoNextChange");

        assert!(
            keymap
                .lookup_wheel(&normal, WheelDirection::Up, KeyModifiers::ALT)
                .is_none()
                && keymap
                    .lookup_wheel(&normal, WheelDirection::Down, KeyModifiers::CONTROL)
                    .is_none()
                && keymap
                    .lookup_wheel(&normal, WheelDirection::Down, KeyModifiers::NONE)
                    .is_none(),
            "the other direction, another modifier, and a bare notch all miss"
        );
    }

    /// Select mode hops by function on the Alt wheel, as normal mode does.
    #[test]
    fn the_select_block_binds_the_wheel_to_the_object_hops() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let select = TestState::new()
            .set("mode", StateValue::String("select".into()))
            .set("pane", StateValue::String("editor".into()));
        let notch = |dir| action_names(keymap.lookup_wheel(&select, dir, KeyModifiers::ALT));

        assert_eq!(
            [notch(WheelDirection::Down), notch(WheelDirection::Up)],
            [only("GotoNextFunction"), only("GotoPrevFunction")],
        );
    }

    #[test]
    fn lookup_wheel_ranks_the_more_specific_predicate_first() {
        let config = parse_config(
            "on key {
                mode == normal { Alt-WheelDown -> GotoNextFunction(); }
                view == diff && mode == normal { Alt-WheelDown -> GotoNextChange(); }
            }",
        );
        let keymap = Keymap::compile(&config);

        let in_diff = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("diff".into()));
        let plain = TestState::new().set("mode", StateValue::String("normal".into()));

        assert_eq!(
            (
                keymap
                    .lookup_wheel(&in_diff, WheelDirection::Down, KeyModifiers::ALT)
                    .expect("bound in the diff view")[0]
                    .name
                    .clone(),
                keymap
                    .lookup_wheel(&plain, WheelDirection::Down, KeyModifiers::ALT)
                    .expect("bound in a plain buffer")[0]
                    .name
                    .clone(),
            ),
            ("GotoNextChange".to_string(), "GotoNextFunction".to_string()),
            "the two-atom diff binding outranks the one-atom mode binding"
        );
    }

    #[test]
    fn a_wheel_key_spells_itself_for_the_overlay_and_for_a_macro() {
        let kp = KeyPart {
            keys: vec![Key::Named("Alt".into()), Key::Named("WheelUp".into())],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("should compile");

        assert_eq!(
            (ck.display_label(), ck.to_key_token()),
            ("A-WhUp".to_string(), "alt-wheelup".to_string()),
            "a wheel key labels and tokenizes by direction"
        );
    }

    #[test]
    fn matches_event() {
        let ck = CompiledKey {
            code: KeyCode::Char('s'),
            modifiers: KeyModifiers::CONTROL,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert!(ck.matches(&key_event(KeyCode::Char('s'), KeyModifiers::CONTROL)));
        assert!(!ck.matches(&key_event(KeyCode::Char('s'), KeyModifiers::NONE)));
        assert!(!ck.matches(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL)));
    }

    #[test]
    fn eval_eq_string() {
        let config = parse_config(r#"on key { mode == "normal" { q -> Quit(); } }"#);
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("mode", StateValue::String("insert".into()));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_eq_ident() {
        let config = parse_config("on key { mode == normal { q -> Quit(); } }");
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        assert!(evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_neq() {
        let config = parse_config(r#"on key { mode != "insert" { q -> Quit(); } }"#);
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("mode", StateValue::String("insert".into()));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_bool() {
        let config = parse_config("on key { has_selection { d -> Cut(); } }");
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };

        let state = TestState::new().set("has_selection", StateValue::Bool(true));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("has_selection", StateValue::Bool(false));
        assert!(!evaluate(&block.predicate.node, &state));

        let state = TestState::new();
        assert!(!evaluate(&block.predicate.node, &state));
    }

    fn predicate_of(src: &str) -> Predicate {
        let config = parse_config(src);
        match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b.predicate.node.clone(),
            _ => panic!("expected predicate block"),
        }
    }

    #[test]
    fn eval_not() {
        let not_selection = predicate_of("on key { !has_selection { d -> Cut(); } }");
        let present = TestState::new().set("has_selection", StateValue::Bool(true));
        assert!(
            !evaluate(&not_selection, &present),
            "Not of a true bool is false"
        );
        assert!(
            evaluate(&not_selection, &TestState::new()),
            "Not of an absent field is true",
        );

        let not_normal = predicate_of(r#"on key { !(mode == "normal") { q -> Quit(); } }"#);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));
        assert!(
            !evaluate(&not_normal, &normal),
            "Not of a matching Eq is false"
        );
        let insert = TestState::new().set("mode", StateValue::String("insert".into()));
        assert!(
            evaluate(&not_normal, &insert),
            "Not of a failing Eq is true"
        );
    }

    #[test]
    fn eval_and() {
        let config =
            parse_config(r#"on key { mode == "normal" && has_selection { d -> Delete(); } }"#);
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };

        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("has_selection", StateValue::Bool(true));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("has_selection", StateValue::Bool(false));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_or() {
        let config =
            parse_config(r#"on key { mode == "normal" || mode == "visual" { y -> Yank(); } }"#);
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };

        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("mode", StateValue::String("visual".into()));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("mode", StateValue::String("insert".into()));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_numeric_comparison() {
        let config = parse_config("on key { count > 1 { j -> MoveDown(); } }");
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };

        let state = TestState::new().set("count", StateValue::Number(5.0));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("count", StateValue::Number(1.0));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn eval_glob_matches() {
        let config = parse_config(r#"on buffer { path ~ "*.rs" { q -> Quit(); } }"#);
        let block = match &config.blocks[0].node.statements[0].node {
            Statement::PredicateBlock(b) => b,
            _ => panic!("expected predicate block"),
        };

        let state = TestState::new().set("path", StateValue::String("main.rs".into()));
        assert!(evaluate(&block.predicate.node, &state));

        let state = TestState::new().set("path", StateValue::String("main.py".into()));
        assert!(!evaluate(&block.predicate.node, &state));
    }

    #[test]
    fn compile_simple_binding() {
        let config = parse_config("on key { q -> Quit(); }");
        let keymap = Keymap::compile(&config);

        assert_eq!(keymap.bindings.len(), 1);
        assert_eq!(keymap.bindings[0].actions[0].name, "Quit");
        assert!(keymap.bindings[0].predicates.is_empty());
    }

    #[test]
    fn compile_with_predicate() {
        let config = parse_config(r#"on key { mode == "normal" { q -> Quit(); } }"#);
        let keymap = Keymap::compile(&config);

        assert_eq!(keymap.bindings.len(), 1);
        assert_eq!(keymap.bindings[0].predicates.len(), 1);
        assert_eq!(keymap.bindings[0].actions[0].name, "Quit");
    }

    #[test]
    fn compile_nested_predicates() {
        let config = parse_config(
            r#"on key {
                mode == "normal" {
                    has_selection {
                        d -> Delete();
                    }
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        assert_eq!(keymap.bindings.len(), 1);
        assert_eq!(keymap.bindings[0].predicates.len(), 2);
    }

    #[test]
    fn compile_fn_expansion() {
        let config = parse_config(
            r#"on key {
                fn motions() {
                    h -> MoveLeft();
                    l -> MoveRight();
                }
                mode == "normal" {
                    motions();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        assert_eq!(keymap.bindings.len(), 2);
        assert_eq!(keymap.bindings[0].actions[0].name, "MoveLeft");
        assert_eq!(keymap.bindings[1].actions[0].name, "MoveRight");
        assert_eq!(keymap.bindings[0].predicates.len(), 1);
    }

    #[test]
    fn lookup_prefers_more_specific() {
        let config = parse_config(
            r#"on key {
                mode == "normal" { q -> MoveLeft(); }
                mode == "normal" && palette_open { q -> MoveRight(); }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("palette_open", StateValue::Bool(true));
        let event = key_event(KeyCode::Char('q'), KeyModifiers::NONE);

        // The later 2-atom binding outscores the earlier 1-atom one.
        let actions = keymap.lookup(&state, &event).expect("should match");
        assert_eq!(actions[0].name, "MoveRight");
    }

    /// Resolve the digit press against `keymap` and return the resulting
    /// [`stoat_action::FocusPane`]'s index, or `None` if nothing bound or the
    /// action dropped.
    fn resolved_focus_index(keymap: &Keymap, state: &TestState, digit: char) -> Option<usize> {
        let event = key_event(KeyCode::Char(digit), KeyModifiers::NONE);
        let (actions, captured) = keymap.lookup_with_capture(state, &event)?;
        let action = resolve_action(&actions[0].name, &actions[0].args, captured)?;
        action
            .as_any()
            .downcast_ref::<stoat_action::FocusPane>()
            .map(|fp| fp.index)
    }

    #[test]
    fn num_placeholder_captures_the_pressed_digit() {
        let config = parse_config(
            r#"on key {
                mode == "tabsel" { num -> FocusPane($num); }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("tabsel".into()));

        assert_eq!(resolved_focus_index(&keymap, &state, '5'), Some(5));
        assert_eq!(resolved_focus_index(&keymap, &state, '9'), Some(9));
    }

    #[test]
    fn an_exact_digit_key_beats_the_num_placeholder() {
        let config = parse_config(
            r#"on key {
                mode == "tabsel" {
                    num -> FocusPane($num);
                    3 -> FocusPane(7);
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("tabsel".into()));

        assert_eq!(
            resolved_focus_index(&keymap, &state, '3'),
            Some(7),
            "the exact 3 binding wins over the placeholder"
        );
        assert_eq!(
            resolved_focus_index(&keymap, &state, '5'),
            Some(5),
            "other digits still flow through the placeholder"
        );
    }

    #[test]
    fn num_placeholder_renders_as_a_digit_range() {
        let kp = KeyPart {
            keys: vec![Key::Named("num".into())],
        };
        let ck = CompiledKey::from_key_part(&kp).expect("num compiles");

        assert!(ck.any_digit);
        assert_eq!(ck.display_label(), "0-9");
        assert_eq!(ck.to_key_token(), "num");
        assert!(ck.matches(&key_event(KeyCode::Char('7'), KeyModifiers::NONE)));
        assert!(!ck.matches(&key_event(KeyCode::Char('a'), KeyModifiers::NONE)));
    }

    #[test]
    fn num_arg_under_an_exact_key_drops() {
        let config = parse_config(
            r#"on key {
                mode == "tabsel" { 5 -> FocusPane($num); }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("tabsel".into()));

        let event = key_event(KeyCode::Char('5'), KeyModifiers::NONE);
        let (actions, captured) = keymap
            .lookup_with_capture(&state, &event)
            .expect("the exact 5 binding matches");

        assert_eq!(captured, None, "an exact key captures no digit");
        assert!(
            resolve_action(&actions[0].name, &actions[0].args, captured).is_none(),
            "$num without a placeholder match drops the action"
        );
    }

    #[test]
    fn lookup_prefers_token_specific_binding_and_falls_back_without_an_index() {
        let config = parse_config(
            r#"on key {
                mode == "space_lsp" { c -> MoveLeft(); }
                mode == "space_lsp" && token == "function" { c -> MoveRight(); }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let event = key_event(KeyCode::Char('c'), KeyModifiers::NONE);

        // Over a function token the 2-atom binding wins.
        let over_function = TestState::new()
            .set("mode", StateValue::String("space_lsp".into()))
            .set("token_known", StateValue::Bool(true))
            .set("token", StateValue::String("function".into()));
        assert_eq!(
            keymap.lookup(&over_function, &event).expect("match")[0].name,
            "MoveRight",
        );

        // With no index `token` is absent, so the token binding fails and the
        // base binding wins.
        let no_index = TestState::new()
            .set("mode", StateValue::String("space_lsp".into()))
            .set("token_known", StateValue::Bool(false));
        assert_eq!(
            keymap.lookup(&no_index, &event).expect("match")[0].name,
            "MoveLeft",
        );
    }

    #[test]
    fn space_lsp_token_bindings_gate_by_cursor_kind() {
        let config = parse_config(
            r#"on key {
                mode == space_lsp {
                    !token_known || token == function { c -> GotoCaller(); }
                    !token_known || token == trait { T -> GotoImplementors(); }
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let c = key_event(KeyCode::Char('c'), KeyModifiers::NONE);
        let t = key_event(KeyCode::Char('T'), KeyModifiers::NONE);

        let over_trait = TestState::new()
            .set("mode", StateValue::String("space_lsp".into()))
            .set("token_known", StateValue::Bool(true))
            .set("token", StateValue::String("trait".into()));
        assert!(
            keymap.lookup(&over_trait, &c).is_none(),
            "the caller binding is unbound over a trait",
        );
        assert_eq!(
            keymap
                .lookup(&over_trait, &t)
                .expect("T binds over a trait")[0]
                .name,
            "GotoImplementors",
        );

        let over_function = TestState::new()
            .set("mode", StateValue::String("space_lsp".into()))
            .set("token_known", StateValue::Bool(true))
            .set("token", StateValue::String("function".into()));
        assert_eq!(
            keymap
                .lookup(&over_function, &c)
                .expect("c binds over a function")[0]
                .name,
            "GotoCaller",
        );
        assert!(
            keymap.lookup(&over_function, &t).is_none(),
            "the implementors binding is unbound over a function",
        );
    }

    /// `c` in the LSP menu takes the comment arm on a comment row and the
    /// caller arm elsewhere. The `comment` guard keeps the arms apart, because
    /// the caller arm also holds on a comment row while no token index exists.
    /// The guarded config lists the caller arm first, so the guard and not the
    /// order picks the arm. The shipped config keeps `C` on `GotoCallee` there.
    #[test]
    fn space_lsp_c_goes_to_the_comment_arm_on_a_comment_row() {
        let config = parse_config(
            r#"on key {
                mode == space_lsp {
                    !comment {
                        !token_known || token == function { c -> GotoCaller(); }
                    }
                    comment { c -> ReflowComment(); }
                }
            }"#,
        );
        let guarded = Keymap::compile(&config);
        let shipped = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let pressed = |keymap: &Keymap, comment: bool, key: char| {
            let state = TestState::new()
                .set("mode", StateValue::String("space_lsp".into()))
                .set("pane", StateValue::String("editor".into()))
                .set("lsp", StateValue::Bool(true))
                .set("token_known", StateValue::Bool(false))
                .set("comment", StateValue::Bool(comment));
            let event = key_event(KeyCode::Char(key), KeyModifiers::NONE);
            action_names(keymap.lookup(&state, &event))
        };
        let then_normal = |name: &str| Some(vec![name.to_string(), "SetMode".to_string()]);

        assert_eq!(
            [
                pressed(&guarded, true, 'c'),
                pressed(&guarded, false, 'c'),
                pressed(&shipped, true, 'c'),
                pressed(&shipped, false, 'c'),
                pressed(&shipped, true, 'C'),
            ],
            [
                only("ReflowComment"),
                only("GotoCaller"),
                then_normal("ReflowComment"),
                then_normal("GotoCaller"),
                then_normal("GotoCallee"),
            ],
        );
    }

    #[test]
    fn lookup_falls_through() {
        let config = parse_config(
            r#"on key {
                mode == "insert" { q -> InsertChar(); }
                q -> Quit();
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        let event = key_event(KeyCode::Char('q'), KeyModifiers::NONE);

        let actions = keymap.lookup(&state, &event).expect("should fall through");
        assert_eq!(actions[0].name, "Quit");
    }

    #[test]
    fn lookup_ties_keep_source_order() {
        let config = parse_config(
            r#"on key {
                mode == "normal" { q -> MoveLeft(); }
                mode != "insert" { q -> MoveRight(); }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        let event = key_event(KeyCode::Char('q'), KeyModifiers::NONE);

        // Both bindings match with one atom each, so the earlier one wins.
        let actions = keymap.lookup(&state, &event).expect("should match");
        assert_eq!(actions[0].name, "MoveLeft");
    }

    fn layered_keymap(user: &str, default: &str) -> Keymap {
        Keymap::layered(
            Keymap::compile(&parse_config(user)),
            Keymap::compile(&parse_config(default)),
        )
    }

    fn normal_state() -> TestState {
        TestState::new().set("mode", StateValue::String("normal".into()))
    }

    #[test]
    fn layered_user_binding_wins_its_key() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { q -> MoveLeft(); } }"#,
            r#"on key { mode == "normal" { q -> MoveRight(); } }"#,
        );

        let actions = keymap
            .lookup(
                &normal_state(),
                &key_event(KeyCode::Char('q'), KeyModifiers::NONE),
            )
            .expect("should match");
        assert_eq!(actions[0].name, "MoveLeft");
    }

    /// Every key [`Keymap::active_keys`] lists in `state`, with the first
    /// action a press of it runs.
    fn listed_keys(keymap: &Keymap, state: &dyn KeymapState) -> Vec<(String, String)> {
        keymap
            .active_keys(state)
            .into_iter()
            .map(|(key, actions)| (key.display_label(), actions[0].name.clone()))
            .collect()
    }

    /// One key bound under two guards that both match. A press reaches the
    /// more specific binding, and help that lists the other offers a key that
    /// does nothing.
    #[test]
    fn a_listing_leaves_out_a_binding_a_press_never_reaches() {
        let keymap = Keymap::compile(&parse_config(
            r#"on key {
                mode == "normal" { q -> MoveLeft(); }
                view == "commits" && mode == "normal" { q -> MoveRight(); }
            }"#,
        ));
        let state = normal_state().set("view", StateValue::String("commits".into()));

        assert_eq!(
            listed_keys(&keymap, &state),
            [("q".to_owned(), "MoveRight".to_owned())],
            "the key lists once, with the action a press runs",
        );
        assert_eq!(
            keymap
                .active_bindings(&state)
                .into_iter()
                .map(|(label, actions)| (label, actions[0].name.clone()))
                .collect::<Vec<_>>(),
            [("q".to_owned(), "MoveRight".to_owned())],
            "the help listing ranks the same way",
        );
    }

    /// A user binding under a broad guard loses its press to a shipped binding
    /// under a narrower one, so the listing names the action that runs.
    #[test]
    fn layered_lists_the_default_that_outranks_a_user_binding() {
        let keymap = layered_keymap(
            r#"on key { mode == "walkthrough" { q -> MoveLeft(); } }"#,
            r#"on key { mode != "normal" && mode != "goto" { q -> MoveRight(); } }"#,
        );
        let state = TestState::new().set("mode", StateValue::String("walkthrough".into()));

        assert_eq!(
            listed_keys(&keymap, &state),
            [("q".to_owned(), "MoveRight".to_owned())],
            "one q binding, the one a press reaches",
        );
    }

    /// A user block never sits at the byte offset of the shipped block it
    /// replaces, so the guards must match wherever each config wrote them.
    #[test]
    fn layered_user_binding_shadows_a_default_written_at_another_offset() {
        let keymap = layered_keymap(
            "# every span below this line shifts\non key { mode == \"normal\" { q -> MoveLeft(); } }",
            r#"on key { mode == "normal" { q -> MoveRight(); } }"#,
        );

        assert_eq!(
            listed_keys(&keymap, &normal_state()),
            [("q".to_owned(), "MoveLeft".to_owned())],
            "one q binding, the user's",
        );
    }

    /// A quoted mode and a bare one name the same state, so either spelling in
    /// a user config shadows the other in the shipped one.
    #[test]
    fn layered_string_guard_shadows_the_same_guard_as_an_ident() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { q -> MoveLeft(); } }"#,
            r#"on key { mode == normal { q -> MoveRight(); } }"#,
        );

        assert_eq!(
            listed_keys(&keymap, &normal_state()),
            [("q".to_owned(), "MoveLeft".to_owned())],
            "one q binding, the user's",
        );
    }

    /// A user replacing a shipped binding writes the block they care about,
    /// not a copy of the guard the shipped block carries. `predicate_atoms`
    /// scores a `Not` as zero for that to hold, so a scoring change that gave
    /// the guard a rank would silently take the key back.
    #[test]
    fn layered_bare_user_binding_wins_the_tie_with_a_guarded_default() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { q -> MoveLeft(); } }"#,
            r#"on key { !modal && mode == "normal" { q -> MoveRight(); } }"#,
        );

        let actions = keymap
            .lookup(
                &normal_state(),
                &key_event(KeyCode::Char('q'), KeyModifiers::NONE),
            )
            .expect("should match");
        assert_eq!(
            actions[0].name, "MoveLeft",
            "the guard adds no rank, so the tie still falls to the user's layer"
        );
    }

    #[test]
    fn layered_default_fills_an_unbound_key() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { q -> MoveLeft(); } }"#,
            r#"on key { mode == "normal" { x -> MoveRight(); } }"#,
        );

        let actions = keymap
            .lookup(
                &normal_state(),
                &key_event(KeyCode::Char('x'), KeyModifiers::NONE),
            )
            .expect("the default fills a key the user never bound");
        assert_eq!(actions[0].name, "MoveRight");
    }

    /// A stale user binding outranks the default for its key, so layering it
    /// keeps that key as dead as replacing the config wholesale did.
    #[test]
    fn layered_drops_a_user_binding_naming_an_unknown_action() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { Down -> WorkspacePickerNext(); } }"#,
            r#"on key { mode == "normal" { Down -> PickerNext(); } }"#,
        );

        let actions = keymap
            .lookup(
                &normal_state(),
                &key_event(KeyCode::Down, KeyModifiers::NONE),
            )
            .expect("the default takes over the key");
        assert_eq!(actions[0].name, "PickerNext");
    }

    #[test]
    fn layered_hides_the_default_a_user_binding_shadows() {
        let keymap = layered_keymap(
            r#"on key { mode == "normal" { q -> MoveLeft(); } }"#,
            r#"on key { mode == "normal" { q -> MoveRight(); } }"#,
        );

        assert_eq!(
            keymap.bindings().count(),
            1,
            "help must not list a default binding nothing triggers"
        );
    }

    #[test]
    fn lookup_no_match() {
        let config = parse_config(r#"on key { mode == "normal" { q -> Quit(); } }"#);
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        let event = key_event(KeyCode::Char('x'), KeyModifiers::NONE);

        assert!(keymap.lookup(&state, &event).is_none());
    }

    #[test]
    fn compile_warns_on_unreachable_set_mode_target() {
        let config = parse_config("on key { i -> SetMode(nomral); }");
        let (_, warnings) = Keymap::compile_with_warnings(&config);
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("nomral"),
            "warning names the ident: {}",
            warnings[0]
        );
    }

    #[test]
    fn compile_no_warning_for_reachable_targets() {
        let config = parse_config(
            r#"on key {
                mode == "diff" { j -> Quit(); }
                i -> SetMode(diff);
                n -> SetMode(normal);
            }"#,
        );
        let (_, warnings) = Keymap::compile_with_warnings(&config);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
    }

    #[test]
    fn default_config_compiles_without_warnings() {
        let config = parse_config(DEFAULT_KEYMAP);
        let (_, warnings) = Keymap::compile_with_warnings(&config);
        assert!(warnings.is_empty(), "shipped config warnings: {warnings:?}");
    }

    /// `Ctrl-Enter` submits as a Job at the palette and at the Run pane
    /// prompt, and the guard leaves the Run pane's key to the palette over it.
    #[test]
    fn ctrl_enter_binds_the_job_submits() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let event = key_event(KeyCode::Enter, KeyModifiers::CONTROL);
        let insert = || TestState::new().set("mode", StateValue::String("insert".into()));
        let palette = || insert().set("modal", StateValue::String("palette".into()));
        let run = |state: TestState| state.set("pane", StateValue::String("run".into()));
        let bound = |state: TestState| {
            keymap
                .lookup(&state, &event)
                .map(|actions| actions[0].name.clone())
        };

        assert_eq!(
            [
                bound(palette()),
                bound(run(insert())),
                bound(run(palette()))
            ],
            [
                Some("PaletteSubmitJob".to_owned()),
                Some("RunSubmitJob".to_owned()),
                Some("PaletteSubmitJob".to_owned()),
            ],
        );
    }

    #[test]
    fn ctrl_j_in_the_run_block_binds_the_move_to_jobs() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("modal", StateValue::String("run_block".into()));
        let event = key_event(KeyCode::Char('j'), KeyModifiers::CONTROL);

        assert_eq!(
            keymap
                .lookup(&state, &event)
                .map(|actions| actions[0].name.clone()),
            Some("PaletteCmdToJobs".to_owned()),
        );
    }

    #[test]
    fn default_keymap_names_only_registered_actions() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        assert_eq!(
            keymap.unknown_actions(),
            Vec::<String>::new(),
            "shipped config binds unknown actions"
        );
    }

    /// A popup keeps every key that it binds, whichever view it opens over, and
    /// the other keys of the view rest until the popup closes.
    ///
    /// The walk reads the binding that each key reaches, in every state in which
    /// a block of a popup and a block of a view hold together.
    #[test]
    fn a_popup_keeps_its_keys_and_rests_those_of_the_view_beneath() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let needed = |binding: &CompiledBinding, field: &str| {
            states_where(&binding.predicates)
                .iter()
                .find_map(|state| state.get(field).cloned())
        };
        let blocks = |field: &str| {
            let mut blocks: Vec<_> = keymap
                .bindings
                .iter()
                .filter(|binding| needed(binding, field).is_some())
                .map(|binding| &binding.predicates)
                .collect();
            blocks.dedup();
            blocks
        };
        let views = blocks("view");

        for popup in blocks("modal") {
            for state in views
                .iter()
                .flat_map(|view| states_where(popup.iter().chain(*view)))
            {
                let of_popup = |binding: &CompiledBinding| {
                    needed(binding, "modal").as_ref() == state.get("modal")
                };
                let popup_keys: Vec<_> = keymap
                    .bindings
                    .iter()
                    .filter(|binding| binding.predicates.iter().all(|p| evaluate(p, &state)))
                    .filter(|binding| of_popup(binding))
                    .map(|binding| &binding.key)
                    .collect();

                let lost: Vec<_> = keymap
                    .effective_bindings(&state)
                    .into_iter()
                    .filter(|winner| match popup_keys.contains(&&winner.key) {
                        true => !of_popup(winner),
                        false => needed(winner, "view").is_some(),
                    })
                    .map(|winner| (winner.key.display_label(), action_calls(&winner.actions)))
                    .collect();
                assert_eq!(lost, [], "every key should skip the view in {state:?}");
            }
        }
    }

    /// The states that set only the fields that `predicates` need.
    ///
    /// Each way through their `||`s gives one state. Two predicates that need
    /// different values of one field give none. A `!` part and an ordering need
    /// no field, so a state can break them.
    fn states_where<'a>(predicates: impl IntoIterator<Item = &'a Predicate>) -> Vec<TestState> {
        fn meet(predicate: &Predicate, state: TestState) -> Vec<TestState> {
            let (field, value) = match predicate {
                Predicate::And(l, r) => {
                    return meet(&l.node, state)
                        .into_iter()
                        .flat_map(|state| meet(&r.node, state))
                        .collect();
                },
                Predicate::Or(l, r) => {
                    return [l, r]
                        .into_iter()
                        .flat_map(|side| meet(&side.node, state.clone()))
                        .collect();
                },
                Predicate::Bool(field) => (field, StateValue::Bool(true)),
                Predicate::Eq(field, value) => {
                    let text = value_str(&value.node).expect("a field compared with a name");
                    (field, StateValue::String(text.into()))
                },
                _ => return vec![state],
            };

            match state.get(&field.node) {
                Some(held) if *held != value => Vec::new(),
                _ => vec![state.set(&field.node, value)],
            }
        }

        predicates
            .into_iter()
            .fold(vec![TestState::new()], |states, predicate| {
                states
                    .into_iter()
                    .flat_map(|state| meet(predicate, state))
                    .collect()
            })
    }

    #[test]
    fn stale_picker_verbs_are_unknown() {
        let keymap = Keymap::compile(&parse_config(
            r#"on key {
                modal == "workspace_picker" {
                    Down -> WorkspacePickerNext();
                    Tab -> WorkspacePickerComplete();
                }
            }"#,
        ));
        assert_eq!(
            keymap.unknown_actions(),
            ["WorkspacePickerComplete", "WorkspacePickerNext"],
            "renamed picker verbs must read as unknown"
        );
    }

    #[test]
    fn set_mode_and_set_var_are_known() {
        let keymap = Keymap::compile(&parse_config(
            r#"on key {
                i -> SetMode(insert);
                x -> SetVar(sidebar, on);
            }"#,
        ));
        assert_eq!(
            keymap.unknown_actions(),
            Vec::<String>::new(),
            "SetMode and SetVar bypass the registry"
        );
    }

    #[test]
    fn question_mark_rebinds_across_modes() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let question = key_event(KeyCode::Char('?'), KeyModifiers::NONE);
        let names_in = |mode: &str| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(&state, &question)
                .unwrap_or_else(|| panic!("? is unbound in {mode}"))
                .iter()
                .map(|resolved| resolved.name.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            names_in("normal"),
            ["OpenHelp"],
            "? opens help directly in normal mode",
        );
        assert_eq!(
            names_in("goto"),
            ["SetMode", "OpenReverseSearchInput"],
            "reverse search relocated to g ?, and the menu hands its mode back \
             before the prompt takes focus",
        );
        assert_eq!(
            names_in("select_goto"),
            ["SetMode", "OpenReverseSearchInput"],
            "the select flavor of the menu orders its two actions the same way",
        );
        assert_eq!(
            names_in("space"),
            ["ToggleKeyHints", "SetMode"],
            "the hints toggle relocated to the space leader",
        );
        assert_eq!(
            names_in("space_buffer"),
            ["OpenHelp"],
            "? still opens help in other sub-modes",
        );
    }

    #[test]
    fn the_default_alt_wheel_walks_changes_in_a_diff_and_functions_elsewhere() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let plain = TestState::new().set("mode", StateValue::String("normal".into()));
        let in_diff = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("diff".into()));
        let bound = |state: &TestState, dir| {
            keymap
                .lookup_wheel(state, dir, KeyModifiers::ALT)
                .expect("alt-wheel is bound")[0]
                .name
                .clone()
        };

        assert_eq!(
            (
                bound(&plain, WheelDirection::Down),
                bound(&plain, WheelDirection::Up),
                bound(&in_diff, WheelDirection::Down),
                bound(&in_diff, WheelDirection::Up),
            ),
            (
                "GotoNextFunction".to_string(),
                "GotoPrevFunction".to_string(),
                "GotoNextChange".to_string(),
                "GotoPrevChange".to_string(),
            ),
            "the two-atom diff block outranks the one-atom normal block"
        );
    }

    #[test]
    fn the_diff_view_binds_the_side_buttons_to_the_bridging_hops() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let plain = TestState::new().set("mode", StateValue::String("normal".into()));
        let in_diff = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("diff".into()));
        let bound = |state: &TestState, button| {
            keymap
                .lookup_side_button(state, button, KeyModifiers::NONE)
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };

        assert_eq!(
            (
                bound(&in_diff, SideButton::Back),
                bound(&in_diff, SideButton::Forward),
                bound(&plain, SideButton::Back),
                bound(&plain, SideButton::Forward),
            ),
            (
                Some(vec!["DiffBack".to_string()]),
                Some(vec!["DiffForward".to_string()]),
                None,
                None,
            ),
            "the diff view binds both buttons, and a plain buffer binds neither"
        );

        let shifted =
            |button| action_names(keymap.lookup_side_button(&in_diff, button, KeyModifiers::SHIFT));
        assert_eq!(
            [shifted(SideButton::Back), shifted(SideButton::Forward)],
            [only("GotoNextGitChange"), only("GotoPrevGitChange")],
            "the shifted buttons walk whole hunks",
        );
    }

    #[test]
    fn the_default_side_buttons_walk_changes_in_the_pinned_goto_and_git_chords() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let goto = TestState::in_repo("space_goto");
        let git = TestState::in_repo("space_git");
        let normal = TestState::in_repo("normal");
        let lookup = |state: &TestState, button, modifiers| {
            keymap
                .lookup_side_button(state, button, modifiers)
                .map(|actions| actions[0].name.clone())
        };
        let bound = |state: &TestState, button| lookup(state, button, KeyModifiers::NONE);
        let shifted = |state: &TestState, button| lookup(state, button, KeyModifiers::SHIFT);

        assert_eq!(
            (
                bound(&goto, SideButton::Forward),
                bound(&goto, SideButton::Back),
                bound(&git, SideButton::Forward),
                bound(&git, SideButton::Back),
                bound(&normal, SideButton::Forward),
                bound(&normal, SideButton::Back),
            ),
            (
                Some("GotoPrevChange".to_string()),
                Some("GotoNextChange".to_string()),
                Some("GotoPrevChange".to_string()),
                Some("GotoNextChange".to_string()),
                None,
                None,
            ),
            "both chords bind forward to their p hop and back to their n hop, \
             and no other mode binds them"
        );
        assert_eq!(
            [
                shifted(&goto, SideButton::Forward),
                shifted(&goto, SideButton::Back),
                shifted(&git, SideButton::Forward),
                shifted(&git, SideButton::Back),
            ],
            [
                "GotoPrevGitChange",
                "GotoNextGitChange",
                "GotoPrevGitChange",
                "GotoNextGitChange",
            ]
            .map(|name| Some(name.to_string())),
            "both chords bind the shifted buttons to their P and N hops",
        );
    }

    /// The git walk takes h in the bracket chords, and N and P in the goto and
    /// git chords and the review mode, beside the structured walk's g, n and
    /// p. A chord arm releases its chord, and a review arm holds the mode.
    #[test]
    fn the_git_walk_keys_sit_beside_the_structured_ones() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |mode: &str, key| {
            keymap
                .lookup(
                    &TestState::in_repo(mode),
                    &key_event(KeyCode::Char(key), KeyModifiers::NONE),
                )
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| match action.args.first().map(|arg| &arg.value) {
                            Some(Value::Ident(mode)) => format!("{} {mode}", action.name),
                            _ => action.name.clone(),
                        })
                        .collect::<Vec<_>>()
                })
        };
        let arms = |actions: &[&str]| Some(actions.iter().map(|name| name.to_string()).collect());

        assert_eq!(
            [
                pressed("bracket_next", 'h'),
                pressed("bracket_prev", 'h'),
                pressed("select_bracket_next", 'h'),
                pressed("select_bracket_prev", 'h'),
                pressed("space_goto", 'N'),
                pressed("space_goto", 'P'),
                pressed("space_git", 'N'),
                pressed("space_git", 'P'),
                pressed("review", 'N'),
                pressed("review", 'P'),
            ],
            [
                arms(&["GotoNextGitChange", "SetMode normal"]),
                arms(&["GotoPrevGitChange", "SetMode normal"]),
                arms(&["GotoNextGitChange", "SetMode select"]),
                arms(&["GotoPrevGitChange", "SetMode select"]),
                arms(&["GotoNextGitChange", "SetMode normal"]),
                arms(&["GotoPrevGitChange", "SetMode normal"]),
                arms(&["GotoNextGitChange", "SetMode normal"]),
                arms(&["GotoPrevGitChange", "SetMode normal"]),
                arms(&["GotoNextGitChange"]),
                arms(&["GotoPrevGitChange"]),
            ],
        );
    }

    #[test]
    fn the_list_views_walk_on_the_arrows_as_well_as_j_and_k() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let bound = |view: &str, code, mods| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String(view.into()));
            keymap
                .lookup(&state, &KeyEvent::new(code, mods))
                .unwrap_or_else(|| panic!("{view} leaves the arrow unbound"))[0]
                .name
                .clone()
        };
        let plain = |view, code| bound(view, code, KeyModifiers::NONE);

        assert_eq!(
            (
                plain("commits", KeyCode::Down),
                plain("commits", KeyCode::Up)
            ),
            ("CommitsNext".to_string(), "CommitsPrev".to_string()),
            "the arrows step the commit selection the way j and k do"
        );
        assert_eq!(
            (plain("rebase", KeyCode::Down), plain("rebase", KeyCode::Up)),
            ("RebaseNext".to_string(), "RebasePrev".to_string()),
            "and the rebase selection"
        );
        assert_eq!(
            (
                bound("rebase", KeyCode::Down, KeyModifiers::SHIFT),
                bound("rebase", KeyCode::Up, KeyModifiers::SHIFT),
            ),
            ("RebaseMoveDown".to_string(), "RebaseMoveUp".to_string()),
            "a shifted arrow moves the entry, mirroring shifted j and k"
        );
        assert_eq!(
            (
                plain("rebase_conflict", KeyCode::Down),
                plain("rebase_conflict", KeyCode::Up),
            ),
            (
                "RebaseConflictNextFile".to_string(),
                "RebaseConflictPrevFile".to_string(),
            ),
            "and the conflict view's file list"
        );
        assert_eq!(
            (
                plain("reword", KeyCode::Left),
                plain("reword", KeyCode::Down),
                plain("reword", KeyCode::Up),
                plain("reword", KeyCode::Right),
            ),
            (
                "MoveLeft".to_string(),
                "MoveDown".to_string(),
                "MoveUp".to_string(),
                "MoveRight".to_string(),
            ),
            "reword takes all four arrows, as it takes h/j/k/l"
        );
        assert_eq!(
            (
                bound("commits", KeyCode::Char('d'), KeyModifiers::CONTROL),
                bound("commits", KeyCode::Char('u'), KeyModifiers::CONTROL),
            ),
            (
                "CommitsDetailDown".to_string(),
                "CommitsDetailUp".to_string(),
            ),
            "the commits diff steps on the keys every list preview steps on"
        );
        assert_eq!(
            (
                plain("commits", KeyCode::PageDown),
                plain("commits", KeyCode::PageUp),
                bound("commits", KeyCode::Char('f'), KeyModifiers::CONTROL),
                bound("commits", KeyCode::Char('b'), KeyModifiers::CONTROL),
            ),
            (
                "CommitsPageDown".to_string(),
                "CommitsPageUp".to_string(),
                "CommitsPageDown".to_string(),
                "CommitsPageUp".to_string(),
            ),
            "and the list pages on the four keys every list modal pages on"
        );
        assert_eq!(
            (
                plain("diff_changes", KeyCode::Down),
                plain("diff_changes", KeyCode::Up),
                bound("diff_changes", KeyCode::Char('d'), KeyModifiers::CONTROL),
                bound("diff_changes", KeyCode::Char('u'), KeyModifiers::CONTROL),
            ),
            (
                "DiffChangesNext".to_string(),
                "DiffChangesPrev".to_string(),
                "DiffChangesHalfPageDown".to_string(),
                "DiffChangesHalfPageUp".to_string(),
            ),
            "the changes view steps on the arrows and half-pages on Ctrl-d and Ctrl-u"
        );
    }

    /// Ctrl-t flips between the two diff layouts, so each screen's Ctrl-t names
    /// the other layout's action, and no other view binds it.
    #[test]
    fn ctrl_t_flips_the_diff_layout_from_either_screen() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let ctrl_t = |view: &str| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String(view.into()));
            keymap
                .lookup(
                    &state,
                    &KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                )
                .map(|actions| actions[0].name.clone())
        };

        assert_eq!(
            [ctrl_t("diff"), ctrl_t("diff_changes"), ctrl_t("file")],
            [
                Some("DiffChanges".to_string()),
                Some("DiffFiles".to_string()),
                None
            ],
        );
    }

    /// A view block scores two atoms against the base block's one, since the
    /// `!modal` negation adds none, so giving the base modes arrows leaves
    /// every list view's own arrows on top.
    #[test]
    fn the_base_modes_move_on_the_arrows_and_extend_on_them_in_select() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let bound = |mode: &str, code, mods| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(&state, &KeyEvent::new(code, mods))
                .unwrap_or_else(|| panic!("{mode} leaves the arrow unbound"))[0]
                .name
                .clone()
        };
        let plain = |mode, code| bound(mode, code, KeyModifiers::NONE);

        assert_eq!(
            (
                plain("normal", KeyCode::Left),
                plain("normal", KeyCode::Down),
                plain("normal", KeyCode::Up),
                plain("normal", KeyCode::Right),
            ),
            (
                "MoveLeft".to_string(),
                "MoveDown".to_string(),
                "MoveUp".to_string(),
                "MoveRight".to_string(),
            ),
            "an arrow moves the cursor in normal mode"
        );
        assert_eq!(
            (
                plain("select", KeyCode::Left),
                plain("select", KeyCode::Down),
                plain("select", KeyCode::Up),
                plain("select", KeyCode::Right),
            ),
            (
                "ExtendLeft".to_string(),
                "ExtendDown".to_string(),
                "ExtendUp".to_string(),
                "ExtendRight".to_string(),
            ),
            "and extends the selection in select mode"
        );
        assert_eq!(
            (
                bound("normal", KeyCode::Down, KeyModifiers::ALT),
                bound("normal", KeyCode::Up, KeyModifiers::ALT),
            ),
            ("ShrinkSelection".to_string(), "ExpandSelection".to_string()),
            "a held Alt still walks the syntax tree, the modifier keying its own binding"
        );
    }

    /// Ctrl-s saves the selection to the jumplist in normal and select mode, as
    /// in Helix, and splits an insert run into two undo steps in insert mode.
    #[test]
    fn ctrl_s_saves_a_selection_outside_insert_mode() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let ctrl_s = |mode: &str| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(
                    &state,
                    &KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                )
                .map(|actions| actions[0].name.clone())
        };

        assert_eq!(
            [ctrl_s("normal"), ctrl_s("select"), ctrl_s("insert")],
            [
                Some("SaveSelection".to_string()),
                Some("SaveSelection".to_string()),
                Some("CommitUndoCheckpoint".to_string()),
            ],
        );
    }

    /// The goto chord and its select flavor carry Helix's LSP gotos and `g a`.
    ///
    /// Every arm hands back normal mode, the select flavor's too, because a
    /// Helix goto lands through a buffer switch that enters normal mode. The
    /// references arm needs no server, since the code index answers it too.
    #[test]
    fn the_goto_chords_carry_the_lsp_gotos() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = |mode: &str, lsp: bool| {
            TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("pane", StateValue::String("editor".into()))
                .set("lsp", StateValue::Bool(lsp))
                .set("token_known", StateValue::Bool(true))
                .set("token", StateValue::String("function".into()))
                .set("prev_buffer", StateValue::Bool(true))
        };
        let pressed = |state: &TestState, key| {
            keymap
                .lookup(state, &key_event(KeyCode::Char(key), KeyModifiers::NONE))
                .map(|actions| action_calls(&actions))
        };
        let then_normal = |action: &str| {
            Some(vec![
                (action.to_string(), Vec::new()),
                ("SetMode".to_string(), vec![Value::Ident("normal".into())]),
            ])
        };

        for mode in ["goto", "select_goto"] {
            let with_lsp = state(mode, true);
            assert_eq!(
                ['d', 'D', 'y', 'r', 's', 'a'].map(|key| pressed(&with_lsp, key)),
                [
                    then_normal("GotoDefinition"),
                    then_normal("GotoDeclaration"),
                    then_normal("GotoTypeDefinition"),
                    then_normal("GotoReferences"),
                    then_normal("GotoImplementation"),
                    then_normal("GotoLastAccessed"),
                ],
                "{mode} carries every goto",
            );

            let without_lsp = state(mode, false);
            assert_eq!(
                [pressed(&without_lsp, 'd'), pressed(&without_lsp, 'r')],
                [None, then_normal("GotoReferences")],
                "{mode} drops the server gotos and keeps references",
            );
        }
    }

    /// Ctrl-a opens the tab prefix from select mode, as it does from normal and
    /// insert mode, so a tab chord needs no Escape first.
    #[test]
    fn ctrl_a_opens_the_tab_prefix_from_select_mode() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let ctrl_a = |mode: &str| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(
                    &state,
                    &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
                )
                .map(|actions| action_calls(&actions))
        };
        let to_prefix = Some(vec![(
            "SetMode".to_string(),
            vec![Value::Ident("prefix".into())],
        )]);

        assert_eq!(
            [ctrl_a("normal"), ctrl_a("insert"), ctrl_a("select")],
            [to_prefix.clone(), to_prefix.clone(), to_prefix],
        );
    }

    /// Reading a tour is a run of steps, so the mode `space W` reaches has to
    /// outlast the key that runs a step.
    #[test]
    fn space_w_holds_the_walkthrough_mode_across_a_step() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space = TestState::on_tour("space");
        let to_walkthrough = keymap
            .lookup(&space, &key_event(KeyCode::Char('W'), KeyModifiers::NONE))
            .expect("W is bound in space mode");
        assert_eq!(to_walkthrough[0].name, "SetMode");
        assert_eq!(
            to_walkthrough[0].args[0].value,
            Value::Ident("walkthrough".into()),
            "space W reaches the mode itself, with no one-shot layer between",
        );

        let walkthrough = TestState::on_tour("walkthrough");
        for (key, action) in [
            (KeyCode::Char('n'), "WalkthroughNext"),
            (KeyCode::Char('p'), "WalkthroughPrev"),
            (KeyCode::Char('s'), "WalkthroughShowNarration"),
            (KeyCode::Right, "WalkthroughForward"),
            (KeyCode::Left, "WalkthroughBackward"),
            (KeyCode::Down, "WalkthroughNext"),
            (KeyCode::Up, "WalkthroughPrev"),
        ] {
            let bound = keymap
                .lookup(&walkthrough, &key_event(key, KeyModifiers::NONE))
                .unwrap_or_else(|| panic!("{key:?} is bound in walkthrough mode"));
            assert_eq!(
                (bound.len(), bound[0].name.as_str()),
                (1, action),
                "{key:?} resets no mode, so a second press steps again",
            );
        }

        let esc = keymap
            .lookup(&walkthrough, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in walkthrough mode");
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));
    }

    /// The wheel walks a view's attention points, which for a tour are its
    /// stops and annotations. A bare notch stays a scroll, so the reader roams
    /// the file and Alt-notches back onto the path.
    #[test]
    fn alt_wheel_walks_the_tour_and_a_bare_notch_does_not() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let walkthrough = TestState::on_tour("walkthrough");

        for (dir, action) in [
            (WheelDirection::Down, "WalkthroughForward"),
            (WheelDirection::Up, "WalkthroughBackward"),
        ] {
            let bound = keymap
                .lookup_wheel(&walkthrough, dir, KeyModifiers::ALT)
                .unwrap_or_else(|| panic!("{dir:?} plus Alt is bound in walkthrough mode"));
            assert_eq!(
                (bound.len(), bound[0].name.as_str()),
                (1, action),
                "the notch steps once and holds the mode",
            );
        }

        assert!(
            keymap
                .lookup_wheel(&walkthrough, WheelDirection::Down, KeyModifiers::NONE)
                .is_none(),
            "an unmodified notch falls through to the scroll",
        );
    }

    /// The names of a lookup's actions, in order.
    fn action_names(actions: Option<Arc<[ResolvedAction]>>) -> Option<Vec<String>> {
        actions.map(|actions| actions.iter().map(|action| action.name.clone()).collect())
    }

    /// The [`action_names`] of a lookup that runs `name` alone.
    fn only(name: &str) -> Option<Vec<String>> {
        Some(vec![name.to_string()])
    }

    #[test]
    fn space_r_holds_the_review_mode_across_a_hop() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space = TestState::in_repo("space");
        let to_review = keymap
            .lookup(&space, &key_event(KeyCode::Char('R'), KeyModifiers::NONE))
            .expect("R is bound in space mode");
        assert_eq!(
            (to_review[0].name.as_str(), &to_review[0].args[0].value),
            ("SetMode", &Value::Ident("review".into())),
            "space R reaches the mode itself, with no one-shot layer between",
        );

        let review = TestState::in_repo("review");
        let pressed =
            |key| action_names(keymap.lookup(&review, &key_event(key, KeyModifiers::NONE)));
        assert_eq!(
            (
                pressed(KeyCode::Char('d')),
                pressed(KeyCode::Char('n')),
                pressed(KeyCode::Char('p')),
                pressed(KeyCode::Char('b')),
                pressed(KeyCode::Char('c')),
            ),
            (
                only("DiffFiles"),
                only("GotoNextChange"),
                only("GotoPrevChange"),
                only("DiffBaseToggle"),
                only("ChangeWalkWrap"),
            ),
            "a hop resets no mode, so a second press hops again",
        );

        let esc = keymap
            .lookup(&review, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in review mode");
        assert_eq!(
            (esc[0].name.as_str(), &esc[0].args[0].value),
            ("SetMode", &Value::Ident("normal".into())),
        );
    }

    #[test]
    fn the_review_mode_walks_from_the_side_buttons_and_alt_wheel() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let review = TestState::in_repo("review");
        let button =
            |button| action_names(keymap.lookup_side_button(&review, button, KeyModifiers::NONE));
        let shifted =
            |button| action_names(keymap.lookup_side_button(&review, button, KeyModifiers::SHIFT));
        let notch = |dir| action_names(keymap.lookup_wheel(&review, dir, KeyModifiers::ALT));

        assert_eq!(
            (
                button(SideButton::Back),
                button(SideButton::Forward),
                notch(WheelDirection::Down),
                notch(WheelDirection::Up),
                shifted(SideButton::Back),
                shifted(SideButton::Forward),
            ),
            (
                only("DiffBack"),
                only("DiffForward"),
                only("GotoNextChange"),
                only("GotoPrevChange"),
                only("GotoNextGitChange"),
                only("GotoPrevGitChange"),
            ),
            "the buttons bridge the walk and the jumplist, the Alt notches walk, \
             and the shifted buttons walk whole hunks",
        );
    }

    /// The changes view walks the hunks on the Alt notches and the side
    /// buttons, as the diff view does, and leaves n, N, p, P, g, and G to the
    /// editor of its focused excerpt. The shifted side buttons walk whole
    /// hunks.
    #[test]
    fn the_changes_view_walks_changes_and_leaves_n_p_and_g_to_the_editor() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let changes = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("diff_changes".into()))
            .set("pane", StateValue::String("editor".into()));
        let key = |c| {
            action_names(keymap.lookup(&changes, &key_event(KeyCode::Char(c), KeyModifiers::NONE)))
        };
        let button =
            |button| action_names(keymap.lookup_side_button(&changes, button, KeyModifiers::NONE));
        let shifted =
            |button| action_names(keymap.lookup_side_button(&changes, button, KeyModifiers::SHIFT));
        let notch = |dir| action_names(keymap.lookup_wheel(&changes, dir, KeyModifiers::ALT));

        assert_eq!(
            (
                (key('n'), key('N'), key('p'), key('P')),
                (notch(WheelDirection::Down), notch(WheelDirection::Up)),
                (button(SideButton::Back), button(SideButton::Forward)),
                (shifted(SideButton::Back), shifted(SideButton::Forward)),
                (key('g'), key('G')),
            ),
            (
                (
                    only("SearchNext"),
                    only("SearchPrev"),
                    only("PasteAfter"),
                    only("PasteBefore"),
                ),
                (only("GotoNextChange"), only("GotoPrevChange")),
                (only("DiffBack"), only("DiffForward")),
                (only("GotoNextGitChange"), only("GotoPrevGitChange")),
                (only("SetMode"), only("GotoLineNumber")),
            ),
        );
    }

    /// In the changes view the view menu opens and folds a fold's unchanged
    /// lines in place of the one-row scroll, and the bracket menus grow the
    /// cursor's hunk on Plus, in normal and in select mode. A plain editor's
    /// `z j` still scrolls.
    #[test]
    fn the_changes_view_z_menu_opens_folds() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let press = |view: &str, mode: &str, c| {
            let state = TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("view", StateValue::String(view.into()))
                .set("pane", StateValue::String("editor".into()));
            action_names(keymap.lookup(&state, &key_event(KeyCode::Char(c), KeyModifiers::NONE)))
        };
        let then_mode = |name: &str| Some(vec![name.to_string(), "SetMode".to_string()]);

        assert_eq!(
            [
                press("diff_changes", "z", 'j'),
                press("diff_changes", "z", 'k'),
                press("diff_changes", "z", 'o'),
                press("diff_changes", "z", 'c'),
                press("diff_changes", "bracket_prev", '+'),
                press("diff_changes", "bracket_next", '+'),
                press("diff_changes", "select_z", 'k'),
                press("diff_changes", "select_bracket_next", '+'),
                press("file", "z", 'j'),
            ],
            [
                then_mode("DiffChangesExpandDown"),
                then_mode("DiffChangesExpandUp"),
                then_mode("DiffChangesExpandAll"),
                then_mode("DiffChangesCollapse"),
                then_mode("DiffChangesExpandUp"),
                then_mode("DiffChangesExpandDown"),
                then_mode("DiffChangesExpandUp"),
                then_mode("DiffChangesExpandDown"),
                then_mode("ScrollDown"),
            ],
        );
    }

    /// The arrows cross the changes view's excerpts in insert mode too, and a
    /// modal open over the view keeps them, since its prompt is in insert mode
    /// as well.
    #[test]
    fn the_changes_view_arrows_cross_excerpts_in_insert_mode() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let arrows = |modal: Option<&str>| {
            let mut state = TestState::new()
                .set("mode", StateValue::String("insert".into()))
                .set("view", StateValue::String("diff_changes".into()))
                .set("pane", StateValue::String("editor".into()));
            if let Some(modal) = modal {
                state = state.set("modal", StateValue::String(modal.into()));
            }
            [KeyCode::Down, KeyCode::Up].map(|code| {
                action_names(keymap.lookup(&state, &key_event(code, KeyModifiers::NONE)))
            })
        };

        assert_eq!(
            [
                arrows(None),
                arrows(Some("finder")),
                arrows(Some("isearch"))
            ],
            [
                [only("DiffChangesNext"), only("DiffChangesPrev")],
                [only("PickerNext"), only("PickerPrev")],
                [only("MoveDown"), only("MoveUp")],
            ],
        );
    }

    /// Escape in the changes view does what it does in the per-file diff, so
    /// the key never closes the view, and q alone closes it.
    #[test]
    fn escape_in_the_changes_view_matches_the_per_file_diff() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let state = |view: &str| {
            TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String(view.into()))
                .set("pane", StateValue::String("editor".into()))
        };
        let (changes, diff) = (state("diff_changes"), state("diff"));
        let key = |state: &TestState, code| {
            action_names(keymap.lookup(state, &key_event(code, KeyModifiers::NONE)))
        };

        assert_eq!(
            (
                key(&changes, KeyCode::Esc),
                key(&changes, KeyCode::Char('q'))
            ),
            (key(&diff, KeyCode::Esc), only("CloseDiffChanges")),
        );
    }

    /// Every list modal answers the same keys with the same verbs.
    ///
    /// The scheme drifted once already, each picker minting its own actions
    /// and its own paging keys. This is what holds the parity: a new modal
    /// that binds its own verbs, or an old one that loses a key, fails here.
    #[test]
    fn every_picker_modal_answers_the_same_keys() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        // Every list modal prompts, so every one of them takes these in insert
        // mode. Help alone also answers them in normal mode, which its own case
        // below covers.
        let insert_modals = [
            "finder",
            "symbols",
            "commit_picker",
            "code_search",
            "palette",
            "help",
            "workspace_picker",
            "location",
            "diagnostics",
            "jumplist",
            "walkthrough_picker",
            "query_finder",
            "pane_finder",
        ];

        let expected = [
            (KeyCode::Up, KeyModifiers::NONE, "PickerPrev"),
            (KeyCode::Down, KeyModifiers::NONE, "PickerNext"),
            (KeyCode::Char('p'), KeyModifiers::CONTROL, "PickerPrev"),
            (KeyCode::Char('n'), KeyModifiers::CONTROL, "PickerNext"),
            (KeyCode::Char('f'), KeyModifiers::CONTROL, "PickerPageDown"),
            (KeyCode::Char('b'), KeyModifiers::CONTROL, "PickerPageUp"),
            (KeyCode::PageDown, KeyModifiers::NONE, "PickerPageDown"),
            (KeyCode::PageUp, KeyModifiers::NONE, "PickerPageUp"),
        ];

        for (modal, mode) in insert_modals.iter().map(|m| (*m, "insert")) {
            let state = TestState::new()
                .set("modal", StateValue::String(modal.into()))
                .set("mode", StateValue::String(mode.into()));
            for (code, mods, action) in expected {
                // The workspace picker's Ctrl-f enters the selected row, so the
                // doubled `Ctrl-a Ctrl-f` chord toggles sessions. PageDown keeps
                // the page step there. The palette's Up walks into its history
                // from the list's first row and steps the list from a lower
                // one. Ctrl-p keeps the plain step.
                let action = match (modal, code, mods) {
                    ("workspace_picker", KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                        "SubmitPromptInput"
                    },
                    ("palette", KeyCode::Up, KeyModifiers::NONE) => "PaletteUp",
                    _ => action,
                };
                let bound = keymap
                    .lookup(&state, &KeyEvent::new(code, mods))
                    .unwrap_or_else(|| panic!("{modal} leaves {code:?} unbound"))[0]
                    .name
                    .clone();
                assert_eq!(bound, action, "{modal} answers {code:?} with {action}");
            }
        }

        // The arrows belong to the list, so the palette recalls its command
        // history on Ctrl-Up and Ctrl-Down.
        let palette = TestState::new()
            .set("modal", StateValue::String("palette".into()))
            .set("mode", StateValue::String("insert".into()));
        let ctrl =
            |code| action_names(keymap.lookup(&palette, &key_event(code, KeyModifiers::CONTROL)));
        assert_eq!(
            (ctrl(KeyCode::Up), ctrl(KeyCode::Down)),
            (only("PromptHistoryPrev"), only("PromptHistoryNext")),
            "the palette recalls its history on Ctrl-Up and Ctrl-Down"
        );

        // Ctrl-d and Ctrl-u belong to the preview, so only the modals that
        // show one bind them. The workspace picker and the Query Finder have none.
        let with_preview = [
            ("finder", "insert"),
            ("symbols", "insert"),
            ("commit_picker", "insert"),
            ("code_search", "insert"),
            ("palette", "insert"),
            ("help", "insert"),
            ("help", "normal"),
            ("location", "insert"),
            ("diagnostics", "insert"),
            ("jumplist", "insert"),
            ("walkthrough_picker", "insert"),
            ("pane_finder", "insert"),
        ];
        for (modal, mode) in with_preview {
            let state = TestState::new()
                .set("modal", StateValue::String(modal.into()))
                .set("mode", StateValue::String(mode.into()));
            let bound = |ch| {
                keymap
                    .lookup(
                        &state,
                        &KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL),
                    )
                    .unwrap_or_else(|| panic!("{modal} leaves C-{ch} unbound"))[0]
                    .name
                    .clone()
            };
            assert_eq!(
                (bound('d'), bound('u')),
                ("PickerDetailDown".to_string(), "PickerDetailUp".to_string()),
                "{modal} scrolls its preview on C-d and C-u"
            );
        }
    }

    #[test]
    fn space_pane_display_binds_digits_to_focus_pane() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let nav = TestState::new().set("mode", StateValue::String("space_pane_nav".into()));
        let enter = keymap
            .lookup(&nav, &key_event(KeyCode::Char('e'), KeyModifiers::NONE))
            .expect("e is bound in space_pane_nav");
        assert_eq!(enter[0].name, "SetMode");
        assert_eq!(
            enter[0].args[0].value,
            Value::Ident("space_pane_display".into())
        );

        let display = TestState::new().set("mode", StateValue::String("space_pane_display".into()));
        let three = keymap
            .lookup(&display, &key_event(KeyCode::Char('3'), KeyModifiers::NONE))
            .expect("3 is bound in space_pane_display");
        assert_eq!(three[0].name, "FocusPane");
        assert_eq!(three[0].args[0].value, Value::Number(3.0));
        assert_eq!(three[1].name, "SetMode");

        let ten = keymap
            .lookup(&display, &key_event(KeyCode::Char('0'), KeyModifiers::NONE))
            .expect("0 is bound in space_pane_display");
        assert_eq!(
            ten[0].args[0].value,
            Value::Number(10.0),
            "0 focuses pane 10"
        );
    }

    #[test]
    fn prefix_ctrl_e_opens_the_pane_picker() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let prefix = TestState::new().set("mode", StateValue::String("prefix".into()));

        let actions = keymap
            .lookup(
                &prefix,
                &key_event(KeyCode::Char('e'), KeyModifiers::CONTROL),
            )
            .map(|actions| action_calls(&actions));
        assert_eq!(
            actions,
            Some(vec![(
                "SetMode".to_string(),
                vec![Value::Ident("space_pane_display".into())]
            )]),
            "Ctrl-e in the prefix opens the pane picker and does nothing else"
        );
    }

    #[test]
    fn plus_and_minus_take_over_increment_and_decrement_from_ctrl_a() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));

        let plus = keymap
            .lookup(&normal, &key_event(KeyCode::Char('+'), KeyModifiers::NONE))
            .expect("+ is bound in normal mode");
        assert_eq!(plus[0].name, "Increment");

        let minus = keymap
            .lookup(&normal, &key_event(KeyCode::Char('-'), KeyModifiers::NONE))
            .expect("- is bound in normal mode");
        assert_eq!(minus[0].name, "Decrement");

        let ctrl_a = keymap
            .lookup(
                &normal,
                &key_event(KeyCode::Char('a'), KeyModifiers::CONTROL),
            )
            .expect("Ctrl-a is bound in normal mode");
        assert_eq!(ctrl_a[0].name, "SetMode");
        assert_eq!(ctrl_a[0].args[0].value, Value::Ident("prefix".into()));

        assert!(
            keymap
                .lookup(
                    &normal,
                    &key_event(KeyCode::Char('x'), KeyModifiers::CONTROL)
                )
                .is_none(),
            "Ctrl-x no longer decrements after the relocation"
        );
    }

    /// The toggle is bound at the root of `on key`, so no mode block opts in
    /// and every mode answers the key. A pinned chord matters most: it hides
    /// the box, and this is how the reader asks for it back.
    #[test]
    fn ctrl_question_toggles_the_key_hints_from_every_mode() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let ctrl_question = key_event(KeyCode::Char('?'), KeyModifiers::CONTROL);

        for mode in ["normal", "insert", "space_goto"] {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            let bound = keymap
                .lookup(&state, &ctrl_question)
                .unwrap_or_else(|| panic!("Ctrl-? is bound in {mode} mode"));
            assert_eq!(
                (bound.len(), bound[0].name.as_str()),
                (1, "ToggleKeyHints"),
                "Ctrl-? toggles the hints in {mode} mode and switches no mode",
            );
        }
    }

    /// Both palette chords are bound at the root of `on key` too, so every mode
    /// answers them, and so does a prompt that a modal owns.
    #[test]
    fn ctrl_colon_and_ctrl_semicolon_open_the_palette_from_every_mode() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        for c in [':', ';'] {
            assert_ctrl_chord_from_every_mode(&keymap, c, "OpenCommandPalette");
        }
    }

    /// Both font chords are bound at the root of `on key`, so every mode
    /// answers them, and so does a prompt that a modal owns.
    #[test]
    fn ctrl_plus_and_ctrl_underscore_step_the_font_from_every_mode() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        assert_ctrl_chord_from_every_mode(&keymap, '+', "FontSizeInc");
        assert_ctrl_chord_from_every_mode(&keymap, '_', "FontSizeDec");
    }

    /// Assert that `Ctrl-<c>` runs `action` alone in three modes and under an
    /// open finder, a sample of the places a root binding of `on key` reaches.
    fn assert_ctrl_chord_from_every_mode(keymap: &Keymap, c: char, action: &str) {
        let in_mode = |mode: &str| TestState::new().set("mode", StateValue::String(mode.into()));
        let in_finder = in_mode("insert").set("modal", StateValue::String("finder".into()));

        for (name, state) in [
            ("normal mode", in_mode("normal")),
            ("insert mode", in_mode("insert")),
            ("space_goto mode", in_mode("space_goto")),
            ("an open finder", in_finder),
        ] {
            let bound = keymap
                .lookup(&state, &key_event(KeyCode::Char(c), KeyModifiers::CONTROL))
                .unwrap_or_else(|| panic!("Ctrl-{c} is bound in {name}"));
            assert_eq!(
                (bound.len(), bound[0].name.as_str()),
                (1, action),
                "Ctrl-{c} runs {action} in {name} and switches no mode",
            );
        }
    }

    /// The git status modal takes the dial chords from the view under it, so
    /// they turn the panel's pair over a diff view and over a plain pane alike.
    #[test]
    fn the_status_modal_takes_the_dial_chords_from_the_view_under_it() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let chords = |pairs: &[(&str, &str)]| {
            let state = pairs.iter().fold(TestState::new(), |state, &(key, value)| {
                state.set(key, StateValue::String(value.into()))
            });
            ['9', '0'].map(|c| {
                let bound = keymap
                    .lookup(&state, &key_event(KeyCode::Char(c), KeyModifiers::SUPER))
                    .unwrap_or_else(|| panic!("super-{c} is bound"));
                bound[0].name.clone()
            })
        };

        assert_eq!(
            [
                chords(&[("mode", "normal"), ("view", "diff")]),
                chords(&[
                    ("mode", "normal"),
                    ("view", "diff"),
                    ("modal", "git_status")
                ]),
                chords(&[("mode", "normal"), ("modal", "git_status")]),
            ],
            [
                ["DiffBold", "DiffSyntax"],
                ["GitStatusBold", "GitStatusSyntax"],
                ["GitStatusBold", "GitStatusSyntax"],
            ],
        );
    }

    /// Tab switches the git status panel's view while the panel is open, and
    /// walks the jump list forward when it is not.
    #[test]
    fn tab_in_the_status_modal_switches_its_view() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let tab = |modal: Option<&str>| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("jump_forward", StateValue::Bool(true));
            let state = match modal {
                Some(modal) => state.set("modal", StateValue::String(modal.into())),
                None => state,
            };
            let bound = keymap
                .lookup(&state, &key_event(KeyCode::Tab, KeyModifiers::NONE))
                .expect("Tab is bound");
            bound[0].name.clone()
        };

        assert_eq!(
            [tab(None), tab(Some("git_status"))],
            ["JumpForward", "GitStatusView"],
        );
    }

    #[test]
    fn ctrl_a_enters_the_prefix_from_insert_but_not_from_a_prompt() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let ctrl_a = key_event(KeyCode::Char('a'), KeyModifiers::CONTROL);

        let insert = TestState::new().set("mode", StateValue::String("insert".into()));
        let entered = keymap
            .lookup(&insert, &ctrl_a)
            .expect("Ctrl-a is bound in insert mode");
        assert_eq!(entered[0].name, "SetMode");
        assert_eq!(entered[0].args[0].value, Value::Ident("prefix".into()));

        let prompt = insert.set("modal", StateValue::String("palette".into()));
        assert!(
            keymap.lookup(&prompt, &ctrl_a).is_none(),
            "an open prompt keeps Ctrl-a out of the prefix"
        );
    }

    #[test]
    fn a_scoped_lookup_ranks_only_bindings_that_name_the_scope() {
        let keymap = Keymap::compile(&parse_config(
            "on key {
                lsp && diags && mode == normal { Ctrl-a -> InsertTab(); }
                mode == normal { Tab -> SmartTab(); }
                pane == terminal && mode == normal { Ctrl-a -> SetMode(prefix); }
            }",
        ));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("pane", StateValue::String("terminal".into()))
            .set("lsp", StateValue::Bool(true))
            .set("diags", StateValue::Bool(true));
        let ctrl_a = key_event(KeyCode::Char('a'), KeyModifiers::CONTROL);
        let tab = key_event(KeyCode::Tab, KeyModifiers::NONE);
        let scoped = |event: &KeyEvent, pane: &str| {
            keymap
                .lookup_scoped(&state, event, "pane", pane)
                .map(|(actions, _)| actions[0].name.clone())
        };

        assert_eq!(
            (
                keymap
                    .lookup(&state, &ctrl_a)
                    .map(|actions| actions[0].name.clone()),
                scoped(&ctrl_a, "terminal"),
                scoped(&tab, "terminal"),
                scoped(&ctrl_a, "editor"),
            ),
            (Some("InsertTab".into()), Some("SetMode".into()), None, None),
            "the three-atom binding wins only the unscoped lookup"
        );
    }

    #[test]
    fn a_pane_at_rest_answers_the_root_control_keys() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let ctrl = |c| key_event(KeyCode::Char(c), KeyModifiers::CONTROL);
        let bare = |code| key_event(code, KeyModifiers::NONE);

        for pane in ["terminal", "agent"] {
            let at_rest = || {
                TestState::new()
                    .set("mode", StateValue::String("normal".into()))
                    .set("pane", StateValue::String(pane.into()))
            };
            let scoped = |state: &TestState, event: KeyEvent| {
                keymap
                    .lookup_scoped(state, &event, "pane", pane)
                    .map(|(actions, _)| action_calls(&actions))
            };
            let under_palette = at_rest().set("modal", StateValue::String("palette".into()));

            assert_eq!(
                (
                    scoped(&at_rest(), ctrl('a')),
                    scoped(&at_rest(), ctrl('?')),
                    scoped(&at_rest(), ctrl(':')),
                    scoped(&at_rest(), ctrl(';')),
                    scoped(&at_rest(), ctrl('+')),
                    scoped(&at_rest(), ctrl('_')),
                    scoped(&at_rest(), bare(KeyCode::Esc)),
                    scoped(&at_rest(), bare(KeyCode::Tab)),
                    scoped(&at_rest(), ctrl('d')),
                    scoped(&under_palette, ctrl('a')),
                    scoped(&under_palette, ctrl('+')),
                ),
                (
                    Some(vec![(
                        "SetMode".to_string(),
                        vec![Value::Ident("prefix".into())]
                    )]),
                    Some(vec![("ToggleKeyHints".to_string(), Vec::new())]),
                    Some(vec![("OpenCommandPalette".to_string(), Vec::new())]),
                    Some(vec![("OpenCommandPalette".to_string(), Vec::new())]),
                    Some(vec![("FontSizeInc".to_string(), Vec::new())]),
                    Some(vec![("FontSizeDec".to_string(), Vec::new())]),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
                "the {pane} pane takes back only Ctrl-a, Ctrl-?, Ctrl-:, Ctrl-;, Ctrl-+, and \
                 Ctrl-_, and only with no modal open"
            );
        }
    }

    /// The Run Block's Escape and Enter win over the commits view's under the
    /// palette.
    #[test]
    fn the_run_block_keys_win_over_a_view_behind_the_palette() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("modal", StateValue::String("run_block".into()))
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("commits".into()));
        let bound = |code| {
            keymap
                .lookup(&state, &key_event(code, KeyModifiers::NONE))
                .map(|actions| action_calls(&actions))
        };

        assert_eq!(
            (bound(KeyCode::Esc), bound(KeyCode::Enter)),
            (
                Some(vec![("CancelPromptInput".to_owned(), Vec::new())]),
                Some(vec![("SubmitPromptInput".to_owned(), Vec::new())]),
            ),
        );
    }

    /// `t` in a Run pane's normal mode flips the newest block's view over the
    /// normal-mode motion, and a modal over the pane keeps the key.
    #[test]
    fn t_in_a_run_pane_binds_the_view_toggle() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let t = key_event(KeyCode::Char('t'), KeyModifiers::NONE);
        let run_pane = || {
            TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("pane", StateValue::String("run".into()))
        };
        let under_finder = run_pane().set("modal", StateValue::String("finder".into()));

        assert_eq!(
            (
                keymap
                    .lookup(&run_pane(), &t)
                    .map(|actions| action_calls(&actions)),
                keymap
                    .lookup_scoped(&under_finder, &t, "pane", "run")
                    .map(|(actions, _)| action_calls(&actions)),
            ),
            (Some(vec![("RunToggleView".to_owned(), Vec::new())]), None),
        );
    }

    /// `Ctrl-j` in a Run pane moves a block to or from the Job Tray in either
    /// mode, and a modal over the pane keeps the key.
    #[test]
    fn ctrl_j_in_a_run_pane_binds_the_job_toggle() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let ctrl_j = key_event(KeyCode::Char('j'), KeyModifiers::CONTROL);
        let run_pane = |mode: &str| {
            TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("pane", StateValue::String("run".into()))
        };
        let calls = |state: &TestState| {
            keymap
                .lookup(state, &ctrl_j)
                .map(|actions| action_calls(&actions))
        };
        let toggle = Some(vec![("RunJobToggle".to_owned(), Vec::new())]);
        let under_palette = run_pane("insert").set("modal", StateValue::String("palette".into()));

        assert_eq!(
            [
                calls(&run_pane("insert")),
                calls(&run_pane("normal")),
                calls(&under_palette),
            ],
            [toggle.clone(), toggle, None],
        );
    }

    /// The actions `code` with `modifiers` resolves to in `mode`, over the two
    /// split panes the pane chords act on.
    fn mode_calls(
        keymap: &Keymap,
        mode: &str,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<Vec<(String, Vec<Value>)>> {
        let state = TestState::split(mode);
        keymap
            .lookup(&state, &key_event(code, modifiers))
            .map(|actions| action_calls(&actions))
    }

    /// `SetMode(normal)` followed by `action`, which is how a prefix chord that
    /// acts on panes ends the chord before it acts.
    fn chord_end_then(action: &str) -> Option<Vec<(String, Vec<Value>)>> {
        Some(vec![
            ("SetMode".to_string(), vec![Value::Ident("normal".into())]),
            (action.to_string(), Vec::new()),
        ])
    }

    #[test]
    fn ca_ctrl_v_and_ctrl_s_split_the_pane() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let ctrl = |c| mode_calls(&keymap, "prefix", KeyCode::Char(c), KeyModifiers::CONTROL);

        assert_eq!(
            (ctrl('v'), ctrl('s')),
            (chord_end_then("SplitDown"), chord_end_then("SplitRight")),
            "the chord leaves the prefix, then splits below or to the right",
        );
    }

    #[test]
    fn ca_focus_keys_move_focus_and_end_the_chord() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let plain = |code| mode_calls(&keymap, "prefix", code, KeyModifiers::NONE);

        assert_eq!(
            [
                mode_calls(&keymap, "prefix", KeyCode::Char('w'), KeyModifiers::CONTROL),
                plain(KeyCode::Char('h')),
                plain(KeyCode::Left),
                plain(KeyCode::Char('j')),
                plain(KeyCode::Down),
                plain(KeyCode::Char('k')),
                plain(KeyCode::Up),
                plain(KeyCode::Char('l')),
                plain(KeyCode::Right),
            ],
            [
                chord_end_then("FocusNext"),
                chord_end_then("FocusLeft"),
                chord_end_then("FocusLeft"),
                chord_end_then("FocusDown"),
                chord_end_then("FocusDown"),
                chord_end_then("FocusUp"),
                chord_end_then("FocusUp"),
                chord_end_then("FocusRight"),
                chord_end_then("FocusRight"),
            ],
            "each focus key leaves the prefix, then moves focus",
        );
    }

    #[test]
    fn ca_prefix_chords_resolve_tab_actions() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let prefix = TestState::with_tabs("prefix", 10.0);

        let toggle = keymap
            .lookup(
                &prefix,
                &key_event(KeyCode::Char('a'), KeyModifiers::CONTROL),
            )
            .expect("Ctrl-a is bound in prefix mode");
        assert_eq!(toggle[0].name, "SetMode");
        assert_eq!(toggle[0].args[0].value, Value::Ident("normal".into()));
        assert_eq!(toggle[1].name, "ToggleTab");

        let picker = keymap
            .lookup(
                &prefix,
                &key_event(KeyCode::Char('f'), KeyModifiers::CONTROL),
            )
            .expect("Ctrl-f is bound in prefix mode");
        assert_eq!(picker[0].name, "SetMode");
        assert_eq!(picker[0].args[0].value, Value::Ident("normal".into()));
        assert_eq!(picker[1].name, "SwitchWorkspace");

        assert_eq!(
            keymap
                .lookup(&prefix, &key_event(KeyCode::Char('c'), KeyModifiers::NONE))
                .expect("c is bound in prefix mode")[1]
                .name,
            "NewTab"
        );
        assert_eq!(
            keymap
                .lookup(&prefix, &key_event(KeyCode::Char('x'), KeyModifiers::NONE))
                .expect("x is bound in prefix mode")[1]
                .name,
            "CloseTab"
        );

        let (three, captured) = keymap
            .lookup_with_capture(&prefix, &key_event(KeyCode::Char('3'), KeyModifiers::NONE))
            .expect("digits are bound in prefix mode");
        assert_eq!(three[1].name, "GotoTab");
        let goto = resolve_action(&three[1].name, &three[1].args, captured)
            .expect("GotoTab resolves with the captured digit");
        assert_eq!(
            goto.as_any()
                .downcast_ref::<stoat_action::GotoTab>()
                .expect("GotoTab")
                .index,
            3,
            "C-a 3 jumps to tab 3 via the num placeholder"
        );

        let ten = keymap
            .lookup(&prefix, &key_event(KeyCode::Char('0'), KeyModifiers::NONE))
            .expect("0 is bound in prefix mode");
        assert_eq!(ten[1].name, "GotoTab");
        assert_eq!(
            ten[1].args[0].value,
            Value::Number(10.0),
            "C-a 0 addresses tab 10, the exact key overriding the placeholder"
        );

        let t = keymap
            .lookup(&prefix, &key_event(KeyCode::Char('t'), KeyModifiers::NONE))
            .expect("t is bound in prefix mode");
        assert_eq!(t[0].name, "SetMode");
        assert_eq!(t[0].args[0].value, Value::Ident("prefix_tab".into()));

        let esc = keymap
            .lookup(&prefix, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in prefix mode");
        assert_eq!(esc[0].name, "SetMode");
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));
    }

    /// The second Ctrl-f of `Ctrl-a Ctrl-f Ctrl-f` lands in the picker's input,
    /// where it enters the selected row rather than paging.
    #[test]
    fn ctrl_f_in_the_workspace_picker_submits_the_selection() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let picker = TestState::new()
            .set("modal", StateValue::String("workspace_picker".into()))
            .set("mode", StateValue::String("insert".into()));

        let actions = keymap
            .lookup(
                &picker,
                &key_event(KeyCode::Char('f'), KeyModifiers::CONTROL),
            )
            .expect("Ctrl-f is bound in the workspace picker");
        assert_eq!(
            actions.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["SubmitPromptInput"]
        );
    }

    #[test]
    fn ctrl_x_in_the_workspace_picker_closes_the_rows_session() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let picker = TestState::new()
            .set("modal", StateValue::String("workspace_picker".into()))
            .set("mode", StateValue::String("insert".into()));
        let ctrl_x = key_event(KeyCode::Char('x'), KeyModifiers::CONTROL);

        assert_eq!(
            action_names(keymap.lookup(&picker, &ctrl_x)),
            only("WorkspacePickerCloseSession")
        );
    }

    #[test]
    fn ca_t_tab_mode_chords_cycle_and_rename() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let tab = TestState::with_tabs("prefix_tab", 2.0);

        let r = keymap
            .lookup(&tab, &key_event(KeyCode::Char('r'), KeyModifiers::NONE))
            .expect("r is bound in prefix_tab mode");
        assert_eq!(r[1].name, "RenameTab");

        let names = |actions: &[ResolvedAction]| {
            actions
                .iter()
                .map(|action| action.name.clone())
                .collect::<Vec<_>>()
        };

        let h = keymap
            .lookup(&tab, &key_event(KeyCode::Char('h'), KeyModifiers::NONE))
            .expect("h is bound in prefix_tab mode");
        assert_eq!(
            names(&h),
            ["SetMode", "PrevTab", "SetMode"],
            "the step resets the mode, switches, and re-enters the chord"
        );
        assert_eq!(
            (&h[0].args[0].value, &h[2].args[0].value),
            (
                &Value::Ident("normal".into()),
                &Value::Ident("prefix_tab".into())
            ),
        );

        let l = keymap
            .lookup(&tab, &key_event(KeyCode::Char('l'), KeyModifiers::NONE))
            .expect("l is bound in prefix_tab mode");
        assert_eq!(names(&l), ["SetMode", "NextTab", "SetMode"]);

        let esc = keymap
            .lookup(&tab, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in prefix_tab mode");
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));

        // With a tab to return to, the toggle outranks the plain end of the
        // chord, since its arm carries one more guard.
        let no_toggle =
            TestState::with_tabs("prefix_tab", 2.0).set("prev_tab", StateValue::Bool(false));
        let ctrl_a = |state: &TestState| {
            let event = key_event(KeyCode::Char('a'), KeyModifiers::CONTROL);
            let actions = keymap
                .lookup(state, &event)
                .expect("Ctrl-a is bound in prefix_tab mode");
            (names(&actions), actions[0].args[0].value.clone())
        };
        let normal = Value::Ident("normal".into());
        assert_eq!(
            [ctrl_a(&tab), ctrl_a(&no_toggle)],
            [
                (
                    vec!["SetMode".to_string(), "ToggleTab".to_string()],
                    normal.clone()
                ),
                (vec!["SetMode".to_string()], normal),
            ],
        );
    }

    /// The Ctrl twins of the step keys move the tab and hold the chord, since
    /// the moved tab keeps the focus. A lone tab has no place to move to.
    #[test]
    fn ca_t_moves_the_tab_on_the_ctrl_steps_only_with_a_second_tab() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let bound = |tabs: f64, code: KeyCode| -> Option<Vec<String>> {
            let state = TestState::with_tabs("prefix_tab", tabs);
            let actions = keymap.lookup(&state, &key_event(code, KeyModifiers::CONTROL))?;
            Some(actions.iter().map(|action| action.name.clone()).collect())
        };
        let one = |name: &str| Some(vec![name.to_string()]);

        assert_eq!(
            [
                bound(2.0, KeyCode::Char('h')),
                bound(2.0, KeyCode::Left),
                bound(2.0, KeyCode::Char('l')),
                bound(2.0, KeyCode::Right),
                bound(1.0, KeyCode::Right),
            ],
            [
                one("MoveTabLeft"),
                one("MoveTabLeft"),
                one("MoveTabRight"),
                one("MoveTabRight"),
                None,
            ],
        );
    }

    #[test]
    fn ca_m_move_mode_chords_move_the_pane_and_hold() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let prefix = TestState::split("prefix");
        let m = keymap
            .lookup(&prefix, &key_event(KeyCode::Char('m'), KeyModifiers::NONE))
            .expect("m is bound in prefix mode");
        assert_eq!(m[0].name, "SetMode");
        assert_eq!(m[0].args[0].value, Value::Ident("prefix_move".into()));

        let mv = TestState::split("prefix_move");

        let h = keymap
            .lookup(&mv, &key_event(KeyCode::Char('h'), KeyModifiers::NONE))
            .expect("h is bound in prefix_move mode");
        assert_eq!(
            h.len(),
            1,
            "a move key holds the mode, resetting nothing so presses repeat"
        );
        assert_eq!(h[0].name, "MovePaneLeft");

        let l = keymap
            .lookup(&mv, &key_event(KeyCode::Char('l'), KeyModifiers::NONE))
            .expect("l is bound in prefix_move mode");
        assert_eq!(l[0].name, "MovePaneRight");

        let n = keymap
            .lookup(&mv, &key_event(KeyCode::Char('n'), KeyModifiers::NONE))
            .expect("n is bound in prefix_move mode");
        assert_eq!(n[0].name, "MovePaneNext");

        let esc = keymap
            .lookup(&mv, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in prefix_move mode");
        assert_eq!(esc[0].name, "SetMode");
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));

        let ctrl_a = keymap
            .lookup(&mv, &key_event(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .expect("Ctrl-a is bound in prefix_move mode");
        assert_eq!(ctrl_a[0].name, "SetMode");
        assert_eq!(ctrl_a[0].args[0].value, Value::Ident("normal".into()));
    }

    #[test]
    fn ca_e_pane_mode_chords_end_the_chord() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let pane = |code, modifiers| mode_calls(&keymap, "prefix_pane", code, modifiers);
        let plain = |code| pane(code, KeyModifiers::NONE);
        let set_mode = |mode: &str| {
            Some(vec![(
                "SetMode".to_string(),
                vec![Value::Ident(mode.into())],
            )])
        };

        assert_eq!(
            mode_calls(&keymap, "prefix", KeyCode::Char('e'), KeyModifiers::NONE),
            set_mode("prefix_pane"),
            "e in the prefix opens the pane mode",
        );
        assert_eq!(
            [
                plain(KeyCode::Char('h')),
                plain(KeyCode::Left),
                plain(KeyCode::Char('j')),
                plain(KeyCode::Down),
                plain(KeyCode::Char('k')),
                plain(KeyCode::Up),
                plain(KeyCode::Char('l')),
                plain(KeyCode::Right),
                plain(KeyCode::Tab),
                plain(KeyCode::Char('d')),
                plain(KeyCode::Char('r')),
                plain(KeyCode::Char('x')),
                plain(KeyCode::Char('f')),
                plain(KeyCode::Esc),
                pane(KeyCode::Char('a'), KeyModifiers::CONTROL),
            ],
            [
                chord_end_then("FocusLeft"),
                chord_end_then("FocusLeft"),
                chord_end_then("FocusDown"),
                chord_end_then("FocusDown"),
                chord_end_then("FocusUp"),
                chord_end_then("FocusUp"),
                chord_end_then("FocusRight"),
                chord_end_then("FocusRight"),
                chord_end_then("FocusNext"),
                chord_end_then("SplitDown"),
                chord_end_then("SplitRight"),
                chord_end_then("ClosePane"),
                chord_end_then("TogglePaneWiden"),
                set_mode("normal"),
                set_mode("normal"),
            ],
            "each pane key ends the chord before it acts, and Escape and Ctrl-a only leave",
        );
    }

    /// `c` in the git chord returns from a review walk while one holds HEAD at
    /// a commit, and turns the change walk's wrap off and on otherwise.
    #[test]
    fn git_chord_c_returns_from_a_walk_and_turns_the_wrap_otherwise() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let names = |state: &TestState| {
            keymap
                .lookup(state, &key_event(KeyCode::Char('c'), KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };
        let walking = TestState::in_repo("space_git").set("checkout", StateValue::Bool(true));
        assert_eq!(
            [names(&walking), names(&TestState::in_repo("space_git"))],
            [
                Some(vec!["ReviewDone".to_string(), "SetMode".to_string()]),
                Some(vec!["ChangeWalkWrap".to_string(), "SetMode".to_string()]),
            ],
        );
    }

    /// The `~` pin holds the mode it is already in, so the chord's own arms
    /// repeat.
    ///
    /// Each arm chains SetMode(normal), which releases the chord unpinned and
    /// which the pin drops. Escape carries the switch alone, so it releases
    /// either way.
    #[test]
    fn space_h_then_tilde_pins_the_git_mode_and_holds_it() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space = TestState::new().set("mode", StateValue::String("space".into()));
        let to_git = keymap
            .lookup(&space, &key_event(KeyCode::Char('h'), KeyModifiers::NONE))
            .expect("h is bound in space mode");
        assert_eq!(to_git[0].name, "SetMode");
        assert_eq!(to_git[0].args[0].value, Value::Ident("space_git".into()));

        let space_git = TestState::in_repo("space_git").set("changes", StateValue::Bool(true));
        let pin = keymap
            .lookup(
                &space_git,
                &key_event(KeyCode::Char('~'), KeyModifiers::NONE),
            )
            .expect("~ is bound in space_git mode");
        assert_eq!(
            (pin.len(), pin[0].name.as_str()),
            (1, "PinMode"),
            "~ pins the mode it is already in",
        );

        for (key, action) in [
            ('n', "GotoNextChange"),
            ('s', "ToggleStageHunk"),
            ('w', "ToggleStageFile"),
            ('W', "ToggleStageAll"),
            ('r', "ForceReloadAll"),
        ] {
            let bound = keymap
                .lookup(
                    &space_git,
                    &key_event(KeyCode::Char(key), KeyModifiers::NONE),
                )
                .expect("the key is bound in space_git mode");
            assert_eq!(
                (bound.len(), bound[0].name.as_str(), bound[1].name.as_str()),
                (2, action, "SetMode"),
                "the work runs first, and the switch a pin drops rides behind it",
            );
        }

        let esc = keymap
            .lookup(&space_git, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in space_git mode");
        assert_eq!(
            (esc.len(), esc[0].name.as_str()),
            (1, "SetMode"),
            "Escape switches and nothing else, which is what releases a pin",
        );
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));
    }

    /// The git chord leaves the diff keys to the diff chord, so none of them
    /// binds under it, even in a repository with a change, a pair, and a diff
    /// view to bind them for.
    #[test]
    fn the_git_chord_binds_no_diff_chord_key() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let state = TestState::in_repo("space_git")
            .set("changes", StateValue::Bool(true))
            .set("pair", StateValue::Bool(true))
            .set("view", StateValue::String("diff".into()));
        let pressed = ['h', 'b', 'e', 'd', 'm', 'M', 'D'].map(|key| {
            action_names(keymap.lookup(&state, &key_event(KeyCode::Char(key), KeyModifiers::NONE)))
        });

        assert_eq!(pressed, [None, None, None, None, None, None, None]);
    }

    /// `space d` opens the diff chord wherever a repository, a change, or a
    /// pair gives the focused file something to diff. A pane with none of them
    /// lists no `d`.
    #[test]
    fn space_d_opens_the_diff_chord_only_with_a_diff_to_show() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |field: Option<&str>| {
            let state = TestState::new().set("mode", StateValue::String("space".into()));
            let state = match field {
                Some(field) => state.set(field, StateValue::Bool(true)),
                None => state,
            };
            keymap
                .lookup(&state, &key_event(KeyCode::Char('d'), KeyModifiers::NONE))
                .map(|bound| {
                    (
                        bound.len(),
                        bound[0].name.clone(),
                        bound[0].args[0].value.clone(),
                    )
                })
        };
        let to_diff = Some((1, "SetMode".to_string(), Value::Ident("space_diff".into())));
        assert_eq!(
            [None, Some("git"), Some("changes"), Some("pair")].map(pressed),
            [None, to_diff.clone(), to_diff.clone(), to_diff],
        );
    }

    /// The chord picks a diff layout, `f` for the per-file diff, `c` for the
    /// changes view, and `x` for the conflict view, and binds no `d` beside
    /// them.
    #[test]
    fn space_d_f_c_and_x_pick_a_diff_layout() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |key| {
            action_names(keymap.lookup(
                &TestState::in_repo("space_diff"),
                &key_event(KeyCode::Char(key), KeyModifiers::NONE),
            ))
        };
        assert_eq!(
            [pressed('f'), pressed('c'), pressed('x'), pressed('d')],
            [
                Some(vec!["DiffFiles".to_string(), "SetMode".to_string()]),
                Some(vec!["DiffChanges".to_string(), "SetMode".to_string()]),
                Some(vec!["Conflict".to_string(), "SetMode".to_string()]),
                None,
            ],
        );
    }

    /// The conflict view lists the conflicted files of the repository, so `x`
    /// binds only where the workspace root is inside one.
    #[test]
    fn space_d_x_binds_only_in_a_repository() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |git| {
            let state = TestState::new()
                .set("mode", StateValue::String("space_diff".into()))
                .set("git", StateValue::Bool(git));
            action_names(keymap.lookup(&state, &key_event(KeyCode::Char('x'), KeyModifiers::NONE)))
        };
        assert_eq!(
            [pressed(true), pressed(false)],
            [
                Some(vec!["Conflict".to_string(), "SetMode".to_string()]),
                None
            ],
        );
    }

    /// A pair diff of two files has no index or HEAD behind it, so the keys
    /// that point the diff at one bind only where no pair stands behind the
    /// focused file.
    #[test]
    fn the_diff_chord_binds_the_git_bases_only_without_a_pair_diff() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |key, pair_diff| {
            let state =
                TestState::in_repo("space_diff").set("pair_diff", StateValue::Bool(pair_diff));
            action_names(keymap.lookup(&state, &key_event(KeyCode::Char(key), KeyModifiers::NONE)))
        };
        for (key, arm) in [
            ('i', ["DiffAgainstIndex", "SetMode"]),
            ('h', ["DiffAgainstHead", "SetMode"]),
            ('b', ["DiffBaseToggle", "SetMode"]),
            ('e', ["SetMode", "DiffBaseEdit"]),
        ] {
            assert_eq!(
                (pressed(key, false), pressed(key, true)),
                (Some(arm.map(String::from).to_vec()), None),
                "{key} in space_diff",
            );
        }
    }

    #[test]
    fn the_diff_chord_binds_the_pair_diff_only_with_a_pair() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let pressed = |key, pair| {
            let state = TestState::new()
                .set("mode", StateValue::String("space_diff".into()))
                .set("pair", StateValue::Bool(pair));
            action_names(keymap.lookup(&state, &key_event(KeyCode::Char(key), KeyModifiers::NONE)))
        };
        let arm = Some(vec!["SetMode".to_string(), "DiffPair".to_string()]);
        assert_eq!(
            [
                pressed('D', true),
                pressed('p', true),
                pressed('D', false),
                pressed('p', false)
            ],
            [arm.clone(), arm, None, None],
        );
    }

    /// The goto twin of the git chord's `~` pin. The goto chord pins on a
    /// doubled `g`, because no goto arm takes `g`.
    #[test]
    fn space_g_twice_pins_the_goto_mode_and_holds_it() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space = TestState::new().set("mode", StateValue::String("space".into()));
        let to_goto = keymap
            .lookup(&space, &key_event(KeyCode::Char('g'), KeyModifiers::NONE))
            .expect("g is bound in space mode");
        assert_eq!(to_goto[0].name, "SetMode");
        assert_eq!(to_goto[0].args[0].value, Value::Ident("space_goto".into()));

        let space_goto =
            TestState::in_repo("space_goto").set("prev_buffer", StateValue::Bool(true));
        let g = keymap
            .lookup(
                &space_goto,
                &key_event(KeyCode::Char('g'), KeyModifiers::NONE),
            )
            .expect("g is bound in space_goto mode");
        assert_eq!(
            (g.len(), g[0].name.as_str()),
            (1, "PinMode"),
            "the second g pins the mode it is already in",
        );

        for (key, action) in [
            ('n', "GotoNextChange"),
            ('p', "GotoPrevChange"),
            ('a', "GotoLastAccessed"),
        ] {
            let bound = keymap
                .lookup(
                    &space_goto,
                    &key_event(KeyCode::Char(key), KeyModifiers::NONE),
                )
                .expect("the key is bound in space_goto mode");
            assert_eq!(
                (bound.len(), bound[0].name.as_str(), bound[1].name.as_str()),
                (2, action, "SetMode"),
                "the work runs first, and the switch a pin drops rides behind it",
            );
        }

        let esc = keymap
            .lookup(&space_goto, &key_event(KeyCode::Esc, KeyModifiers::NONE))
            .expect("Escape is bound in space_goto mode");
        assert_eq!(
            (esc.len(), esc[0].name.as_str()),
            (1, "SetMode"),
            "Escape switches and nothing else, which is what releases a pin",
        );
        assert_eq!(esc[0].args[0].value, Value::Ident("normal".into()));
    }

    #[test]
    fn space_g_opens_the_goto_submode_and_a_reaches_the_last_buffer() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space = TestState::new().set("mode", StateValue::String("space".into()));
        let g = keymap
            .lookup(&space, &key_event(KeyCode::Char('g'), KeyModifiers::NONE))
            .expect("g is bound in space mode");
        assert_eq!(g[0].name, "SetMode");
        assert_eq!(g[0].args[0].value, Value::Ident("space_goto".into()));

        // With no other buffer to return to, the switch does nothing, so `a`
        // binds only once the pane has shown one.
        let a_in = |mode: &str, prev_buffer: bool| {
            let state = TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("prev_buffer", StateValue::Bool(prev_buffer));
            keymap
                .lookup(&state, &key_event(KeyCode::Char('a'), KeyModifiers::NONE))
                .map(|actions| actions[0].name.clone())
        };
        let last = Some("GotoLastAccessed".to_owned());
        assert_eq!(
            [
                a_in("space_goto", false),
                a_in("goto", false),
                a_in("space_goto", true),
                a_in("goto", true),
            ],
            [None, None, last.clone(), last],
            "g a and space g a reach the same action, and only with a buffer to return to",
        );
    }

    #[test]
    fn diff_view_does_not_shadow_normal_mode_keys() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let diff = TestState::new()
            .set("view", StateValue::String("diff".into()))
            .set("pane", StateValue::String("editor".into()))
            .set("mode", StateValue::String("normal".into()));
        let m = keymap
            .lookup(&diff, &key_event(KeyCode::Char('m'), KeyModifiers::NONE))
            .expect("m falls through to the normal-mode match binding");
        assert_eq!(m[0].name, "SetMode");
        assert_eq!(m[0].args[0].value, Value::Ident("match".into()));
        assert!(
            keymap
                .lookup(&diff, &key_event(KeyCode::Char('M'), KeyModifiers::NONE))
                .is_none(),
            "M is unbound in the diff view, matching plain normal mode",
        );
    }

    #[test]
    fn space_buffer_binds_d_to_close_buffer() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_buffer = TestState::new()
            .set("mode", StateValue::String("space_buffer".into()))
            .set("pane", StateValue::String("editor".into()));
        let d = keymap
            .lookup(
                &space_buffer,
                &key_event(KeyCode::Char('d'), KeyModifiers::NONE),
            )
            .expect("d is bound in space_buffer");
        assert_eq!(d[0].name, "CloseBuffer");
        assert_eq!(d[1].name, "SetMode");
    }

    #[test]
    fn space_data_binds_t_to_the_presentation_toggle() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let t = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('t'), KeyModifiers::NONE),
            )
            .expect("t is bound in space_data");

        assert_eq!(
            t.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["ToggleDataView", "SetMode"],
        );
    }

    #[test]
    fn space_data_binds_c_to_the_view_cycle() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let c = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('c'), KeyModifiers::NONE),
            )
            .expect("c is bound in space_data");

        assert_eq!(
            c.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["CycleDataView", "SetMode"],
        );
    }

    #[test]
    fn space_data_binds_v_to_the_view_format_toggle() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let v = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('v'), KeyModifiers::NONE),
            )
            .expect("v is bound in space_data");

        assert_eq!(
            v.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["ToggleViewFormat", "SetMode"],
        );
    }

    #[test]
    fn space_data_binds_s_to_sort_keys() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let s = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('s'), KeyModifiers::NONE),
            )
            .expect("s is bound in space_data");

        assert_eq!(
            s.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["SortKeys", "SetMode"],
        );
    }

    #[test]
    fn space_data_binds_f_to_format() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let f = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('f'), KeyModifiers::NONE),
            )
            .expect("f is bound in space_data");

        assert_eq!(
            f.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["Format", "SetMode"],
        );
    }

    #[test]
    fn the_data_submenu_binds_q() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let q = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('q'), KeyModifiers::NONE),
            )
            .expect("q is bound in space_data");

        assert_eq!(
            q.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["TableFocusQuery", "SetMode"],
        );
    }

    /// In the normal mode of a query hosted over a structured file's text,
    /// Escape discards a `set`'s preview or else gives the keys back to the
    /// text, Tab gives them back, and Enter writes the preview into the file.
    #[test]
    fn escape_tab_and_enter_in_a_hosted_query_reach_its_preview_and_the_text() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("file".into()))
            .set("pane", StateValue::String("editor".into()))
            .set("table_focus", StateValue::String("query".into()));
        let names = [KeyCode::Esc, KeyCode::Tab, KeyCode::Enter].map(|code| {
            keymap
                .lookup(&state, &key_event(code, KeyModifiers::NONE))
                .expect("the key is bound in the hosted query")
                .iter()
                .map(|action| action.name.clone())
                .collect::<Vec<_>>()
        });

        assert_eq!(
            names,
            [
                ["DiscardQueryWrites"],
                ["TableFocusGrid"],
                ["ApplyQueryWrites"]
            ]
        );
    }

    /// While no scan is out, Escape means in the query and in the text what it means there
    /// without a large file. The Blame Card over the text and a modal close ahead of a scan.
    #[test]
    fn escape_stops_a_scan_from_the_query_and_the_text() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let escape = |(focus, scan, over): (&str, bool, &str)| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String("file".into()))
                .set("pane", StateValue::String("editor".into()))
                .set("table_focus", StateValue::String(focus.into()))
                .set("table_scan", StateValue::Bool(scan));
            let state = match over {
                "card" => ["blame", "blame_card"]
                    .into_iter()
                    .fold(state, |state, field| {
                        state.set(field, StateValue::Bool(true))
                    }),
                "" => state,
                modal => state.set("modal", StateValue::String(modal.into())),
            };
            let actions = keymap
                .lookup(&state, &key_event(KeyCode::Esc, KeyModifiers::NONE))
                .expect("Escape is bound in normal mode");
            actions[0].name.clone()
        };

        assert_eq!(
            [
                ("query", true, ""),
                ("grid", true, ""),
                ("query", false, ""),
                ("grid", false, ""),
                ("grid", true, "card"),
                ("query", true, "help"),
                ("grid", true, "help"),
            ]
            .map(escape),
            [
                "CancelQueryRun",
                "CancelQueryRun",
                "DiscardQueryWrites",
                "DismissKeyHints",
                "BlameCardClose",
                "CloseHelp",
                "CloseHelp",
            ],
        );
    }

    /// The arrows in a hosted query that walks the history of its file recall an
    /// older and a newer query, in normal and in insert mode. In any other query
    /// they move the cursor, which insert mode does without a binding.
    #[test]
    fn arrows_in_an_empty_hosted_query_walk_its_history() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let arrows = |mode: &str, walks| {
            let state = TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("view", StateValue::String("file".into()))
                .set("pane", StateValue::String("editor".into()))
                .set("table_focus", StateValue::String("query".into()))
                .set("table_history", StateValue::Bool(walks));
            [KeyCode::Up, KeyCode::Down].map(|code| {
                let actions = keymap.lookup(&state, &key_event(code, KeyModifiers::NONE))?;
                Some(
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>(),
                )
            })
        };

        let one = |name: &str| Some(vec![name.to_string()]);
        let walk = ["QueryHistoryPrev", "QueryHistoryNext"].map(one);
        assert_eq!(
            [
                arrows("normal", true),
                arrows("insert", true),
                arrows("normal", false),
                arrows("insert", false),
            ],
            [
                walk.clone(),
                walk,
                ["MoveUp", "MoveDown"].map(one),
                [None, None],
            ],
        );
    }

    /// Enter in the normal mode of a pane that shows its query's result opens the
    /// records behind the row. A Value Menu over the result keeps an Enter of its
    /// own, and over the file's own text Enter does what it does in any editor.
    ///
    /// Backspace over those records goes back to the result. It does nothing in
    /// the query over them, in the result, and in the text of any other file, and
    /// insert mode keeps it for the text.
    #[test]
    fn enter_in_a_result_pane_drills_into_its_records() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let bound = |code, mode: &str, focus: &str, shows: Option<&str>| {
            let state = TestState::new()
                .set("mode", StateValue::String(mode.into()))
                .set("view", StateValue::String("file".into()))
                .set("pane", StateValue::String("editor".into()))
                .set("table_focus", StateValue::String(focus.into()));
            let state = match shows {
                Some(shows) => state.set("table_result", StateValue::String(shows.into())),
                None => state,
            };
            let actions = keymap.lookup(&state, &key_event(code, KeyModifiers::NONE))?;
            Some(
                actions
                    .iter()
                    .map(|action| action.name.clone())
                    .collect::<Vec<_>>(),
            )
        };

        let enter = [
            ("grid", Some("derived")),
            ("menu", Some("derived")),
            ("grid", Some("drill")),
            ("grid", None),
        ]
        .map(|(focus, shows)| bound(KeyCode::Enter, "normal", focus, shows));
        let backspace = [
            ("normal", "grid", Some("drill")),
            ("normal", "query", Some("drill")),
            ("insert", "grid", Some("drill")),
            ("normal", "grid", Some("derived")),
            ("normal", "grid", None),
        ]
        .map(|(mode, focus, shows)| bound(KeyCode::Backspace, mode, focus, shows));

        let one = |name: &str| Some(vec![name.to_string()]);
        assert_eq!(
            (enter, backspace),
            (
                [
                    "DrillIntoRecords",
                    "TableMenuAccept",
                    "RunSubmit",
                    "RunSubmit"
                ]
                .map(one),
                [one("DrillBack"), None, None, None, None],
            ),
        );
    }

    /// `space v` over a data file opens the Value Menu, and the space menu of
    /// any other file leaves `v` unbound.
    #[test]
    fn space_v_opens_the_value_menu() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let v = |tabular: bool| {
            let state = TestState::new()
                .set("mode", StateValue::String("space".into()))
                .set("pane", StateValue::String("editor".into()))
                .set("tabular", StateValue::Bool(tabular));
            keymap
                .lookup(&state, &key_event(KeyCode::Char('v'), KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };

        assert_eq!(
            [v(true), v(false)],
            [
                Some(vec!["ValueMenuOpen".to_string(), "SetMode".to_string()]),
                None
            ],
        );
    }

    /// While the Value Menu over a structured file's text holds the keys, each
    /// row's letter carries the row out, the arrows move the selection, Enter
    /// carries the selected row out, and Escape and `q` close the menu.
    #[test]
    fn the_value_menu_takes_its_letters_and_the_arrows() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("file".into()))
            .set("pane", StateValue::String("editor".into()))
            .set("table_focus", StateValue::String("menu".into()));
        let keys = [
            KeyCode::Char('f'),
            KeyCode::Char('F'),
            KeyCode::Char('s'),
            KeyCode::Char('k'),
            KeyCode::Char('y'),
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Char('q'),
        ];
        let names = keys.map(|code| {
            keymap
                .lookup(&state, &key_event(code, KeyModifiers::NONE))
                .expect("the key is bound in the value menu")
                .iter()
                .map(|action| action.name.clone())
                .collect::<Vec<_>>()
        });

        assert_eq!(
            names,
            [
                ["ValueMenuFilter"],
                ["ValueMenuFilterNot"],
                ["ValueMenuSort"],
                ["ValueMenuSelect"],
                ["ValueMenuCopyPath"],
                ["TableMenuNext"],
                ["TableMenuPrev"],
                ["TableMenuAccept"],
                ["TableMenuClose"],
                ["TableMenuClose"],
            ],
        );
    }

    /// A bare `=` formats the selection, which a language server serves,
    /// while the data menu's `f` formats a whole data file without one.
    #[test]
    fn a_bare_equals_formats_the_selection_through_the_server() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let names = |mode: &str| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(&state, &key_event(KeyCode::Char('='), KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };

        let selection = Some(vec!["FormatSelections".to_string()]);
        assert_eq!(
            ["normal", "select"].map(names),
            [selection.clone(), selection]
        );
    }

    /// The view menu folds on `a` and hands back the mode it was opened from.
    #[test]
    fn z_binds_a_to_the_fold_toggle() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let pressed = ["z", "select_z"].map(|mode| {
            let state = TestState::new().set("mode", StateValue::String(mode.into()));
            keymap
                .lookup(&state, &key_event(KeyCode::Char('a'), KeyModifiers::NONE))
                .expect("a is bound in the view menu")
                .iter()
                .map(|action| match action.args.first().map(|arg| &arg.value) {
                    Some(Value::Ident(mode)) => format!("{} {mode}", action.name),
                    _ => action.name.clone(),
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            pressed,
            [
                ["ToggleFold", "SetMode normal"],
                ["ToggleFold", "SetMode select"],
            ],
        );
    }

    /// The default config's catalog block binds the panel's keys in its
    /// order, `Tab` and `Ret` with the labels the panel's foot lists.
    #[test]
    fn the_catalog_block_binds_its_keys() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("table".into()))
            .set("table_focus", StateValue::String("catalog".into()));
        let scoped: Vec<_> = keymap
            .scoped_bindings(&state, "table_focus", "catalog")
            .into_iter()
            .map(|(key, actions, label)| (key, action_calls(actions), label.map(str::to_owned)))
            .collect();
        let binding = |key: &str, action: &str, label: Option<&str>| {
            (
                key.to_string(),
                vec![(action.to_string(), Vec::<Value>::new())],
                label.map(str::to_owned),
            )
        };

        assert_eq!(
            scoped,
            [
                binding("Tab", "TableFocusGrid", Some("grid")),
                binding("Esc", "TableFocusGrid", None),
                binding("j", "TableCatalogNext", None),
                binding("Dn", "TableCatalogNext", None),
                binding("k", "TableCatalogPrev", None),
                binding("Up", "TableCatalogPrev", None),
                binding("Ret", "TableCatalogOpen", Some("open")),
                binding("i", "TableCatalogImport", Some("import csv")),
                binding("n", "TableCatalogNew", Some("new table")),
                binding("d", "TableCatalogDrop", Some("drop")),
                binding("q", "TableView", None),
            ],
        );
    }

    /// `J` in a catalog view's grid answers on a cell, on the row numbers, and
    /// on a detail row alike, where the pick itself refuses all but a cell.
    /// `Escape` drops a held pick, and with none it resolves as it does in a
    /// grid with neither flag.
    #[test]
    fn the_catalog_grid_binds_the_join_keys() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let grid = |spot: &str, flags: &[(&str, bool)]| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String("table".into()))
                .set("table_focus", StateValue::String("grid".into()))
                .set("table_spot", StateValue::String(spot.into()));
            flags.iter().fold(state, |state, &(name, on)| {
                state.set(name, StateValue::Bool(on))
            })
        };
        let names = |state: &TestState, code: KeyCode| {
            keymap
                .lookup(state, &key_event(code, KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };
        let catalog = [("table_catalog", true)];
        let pick = |spot| names(&grid(spot, &catalog), KeyCode::Char('J'));
        let escape = |join| {
            names(
                &grid("cell", &[("table_catalog", true), ("table_join", join)]),
                KeyCode::Esc,
            )
        };
        let picked = Some(vec!["TableJoinPick".to_string()]);

        assert_eq!(
            [
                pick("cell"),
                pick("lead"),
                pick("detail"),
                escape(true),
                escape(false),
            ],
            [
                picked.clone(),
                picked.clone(),
                picked,
                Some(vec!["TableJoinDrop".to_string()]),
                names(&grid("cell", &[]), KeyCode::Esc),
            ],
        );
    }

    /// The rows of a hosted `flatten` in place of a file's text take each key that
    /// moves a table view's cursor and the two that go to its query, and `u` and
    /// `U` step the file. With the text in view, and while the query has the keys,
    /// the same keys act on a text.
    #[test]
    fn the_flatten_table_takes_the_grid_keys() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let over = |view: &str, focus: &str, flatten| {
            TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String(view.into()))
                .set("table_focus", StateValue::String(focus.into()))
                .set("table_flatten", StateValue::Bool(flatten))
        };
        let names = |state: &TestState, code, modifiers| {
            action_names(keymap.lookup(state, &key_event(code, modifiers)))
        };

        let flatten = over("file", "grid", true);
        let table = over("table", "grid", false);
        let plain = [
            KeyCode::Char('j'),
            KeyCode::Down,
            KeyCode::Char('k'),
            KeyCode::Up,
            KeyCode::Char('h'),
            KeyCode::Left,
            KeyCode::Char('l'),
            KeyCode::Right,
            KeyCode::Char('g'),
            KeyCode::Char('G'),
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Char('i'),
            KeyCode::Tab,
        ]
        .map(|code| (code, KeyModifiers::NONE));
        let paged = ['f', 'b'].map(|key| (KeyCode::Char(key), KeyModifiers::CONTROL));
        for (code, modifiers) in plain.into_iter().chain(paged) {
            assert_eq!(
                names(&flatten, code, modifiers),
                names(&table, code, modifiers),
                "{code:?} should act as over a table view",
            );
        }

        let read = |state| {
            ['j', 'i', 'u', 'U'].map(|key| names(state, KeyCode::Char(key), KeyModifiers::NONE))
        };
        let insert = vec!["EnterInsertMode".to_string(), "SetMode".to_string()];
        let text = [only("MoveDown"), Some(insert), only("Undo"), only("Redo")];
        assert_eq!(
            [
                read(&flatten),
                read(&over("file", "grid", false)),
                read(&over("file", "query", true)),
            ],
            [
                ["TableDown", "TableEditQuery", "Undo", "Redo"].map(only),
                text.clone(),
                text,
            ],
        );
    }

    /// The drop confirm opens over the catalog panel, whose block the modal
    /// guard then sets aside. The confirm's block takes `Enter` and `Escape`,
    /// and the panel's `j` binds nothing under it.
    #[test]
    fn the_drop_confirm_takes_enter_and_escape_from_the_catalog() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("table".into()))
            .set("table_focus", StateValue::String("catalog".into()))
            .set("modal", StateValue::String("table_drop".into()));
        let names = |code: KeyCode| {
            keymap
                .lookup(&state, &key_event(code, KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };

        assert_eq!(
            [
                names(KeyCode::Enter),
                names(KeyCode::Esc),
                names(KeyCode::Char('j')),
            ],
            [
                Some(vec!["TableDropAccept".to_string()]),
                Some(vec!["TableDropCancel".to_string()]),
                None,
            ],
        );
    }

    /// `Tab` in a table's query gives the catalog panel the keys while the
    /// view draws one, and gives the grid them back otherwise.
    #[test]
    fn tab_in_the_query_goes_to_the_catalog_only_with_a_panel() {
        let keymap = Keymap::compile(&parse_config(DEFAULT_KEYMAP));
        let tab = |catalog: bool| {
            let state = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String("table".into()))
                .set("table_focus", StateValue::String("query".into()))
                .set("table_catalog", StateValue::Bool(catalog));
            keymap
                .lookup(&state, &key_event(KeyCode::Tab, KeyModifiers::NONE))
                .expect("Tab is bound in the query")
                .iter()
                .map(|action| action.name.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [tab(true), tab(false)],
            [["TableFocusCatalog"], ["TableFocusGrid"]],
        );
    }

    #[test]
    fn space_data_binds_i_to_the_import() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_data = TestState::new().set("mode", StateValue::String("space_data".into()));
        let i = keymap
            .lookup(
                &space_data,
                &key_event(KeyCode::Char('i'), KeyModifiers::NONE),
            )
            .expect("i is bound in space_data");

        assert_eq!(
            i.iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            ["TableImport", "SetMode"],
        );
    }

    /// Enter in a table's grid applies a pending write in either layout, and
    /// with none it keeps the cell editor in the grid layout and the open in
    /// the tree layout. On the row numbers it opens the row, a pending write
    /// or not.
    #[test]
    fn enter_applies_a_pending_write_in_the_grid() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let enter = |layout: &str, pending: bool, spot: &str| {
            let grid = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String("table".into()))
                .set("table_focus", StateValue::String("grid".into()))
                .set("table_layout", StateValue::String(layout.into()))
                .set("table_pending", StateValue::Bool(pending))
                .set("table_spot", StateValue::String(spot.into()));
            keymap
                .lookup(&grid, &key_event(KeyCode::Enter, KeyModifiers::NONE))
                .expect("Enter is bound in the grid")
                .iter()
                .map(|action| action.name.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [
                enter("grid", true, "cell"),
                enter("tree", true, "cell"),
                enter("grid", false, "cell"),
                enter("tree", false, "cell"),
                enter("grid", true, "lead"),
            ],
            [
                ["TableApply"],
                ["TableApply"],
                ["TableCellEdit"],
                ["TableExpand"],
                ["TableRowOpen"],
            ],
        );
    }

    /// Escape in a table's grid takes the Import Notice down while it shows.
    /// With no notice it dismisses the key hints as in any normal-mode pane,
    /// as a state without the word reads.
    #[test]
    fn escape_dismisses_the_import_notice_in_the_grid() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let escape = |notice: Option<bool>| {
            let grid = TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("view", StateValue::String("table".into()))
                .set("table_focus", StateValue::String("grid".into()));
            let grid = match notice {
                Some(notice) => grid.set("table_notice", StateValue::Bool(notice)),
                None => grid,
            };
            keymap
                .lookup(&grid, &key_event(KeyCode::Esc, KeyModifiers::NONE))
                .map(|actions| {
                    actions
                        .iter()
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                })
        };

        let resolved = |name: &str| Some(vec![name.to_string()]);
        assert_eq!(
            [escape(Some(true)), escape(Some(false)), escape(None)],
            [
                resolved("TableNoticeClose"),
                resolved("DismissKeyHints"),
                resolved("DismissKeyHints"),
            ],
        );
    }

    #[test]
    fn the_git_chord_binds_its_mode_toggles() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);

        let space_git = TestState::in_repo("space_git");
        for (key, action) in [('f', "FollowChanges"), ('R', "LiveReload")] {
            let bound = keymap
                .lookup(
                    &space_git,
                    &key_event(KeyCode::Char(key), KeyModifiers::NONE),
                )
                .expect("the key is bound in space_git");
            let names: Vec<&str> = bound
                .iter()
                .map(|resolved| resolved.name.as_str())
                .collect();
            assert_eq!(names, [action, "SetMode"], "{key} in space_git");
        }
    }

    /// The git chord opens the git status modal on `i`, inside a repository
    /// only, and `t` binds nothing. The mode switch leads, so it lands before
    /// the modal takes the keys.
    #[test]
    fn the_git_chord_opens_git_status_on_i() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let in_repo = TestState::in_repo("space_git");
        let outside = TestState::new().set("mode", StateValue::String("space_git".into()));
        let pressed = |state: &TestState, key| {
            action_names(keymap.lookup(state, &key_event(KeyCode::Char(key), KeyModifiers::NONE)))
        };

        assert_eq!(
            [
                pressed(&in_repo, 'i'),
                pressed(&in_repo, 't'),
                pressed(&outside, 'i'),
            ],
            [
                Some(vec!["SetMode".to_string(), "GitStatus".to_string()]),
                None,
                None
            ],
        );
    }

    /// The diff chord's `r` turns following and live reload on together, and
    /// only inside a repository, as the git chord's follow keys do.
    #[test]
    fn the_diff_chord_binds_follow_reload_in_a_repo() {
        let config = parse_config(DEFAULT_KEYMAP);
        let keymap = Keymap::compile(&config);
        let r = key_event(KeyCode::Char('r'), KeyModifiers::NONE);
        let outside = TestState::new().set("mode", StateValue::String("space_diff".into()));

        assert_eq!(
            [
                action_names(keymap.lookup(&TestState::in_repo("space_diff"), &r)),
                action_names(keymap.lookup(&outside, &r)),
            ],
            [
                Some(vec!["FollowReload".to_string(), "SetMode".to_string()]),
                None
            ],
        );
    }

    #[test]
    fn default_config_pins_every_setting_default() {
        let config = parse_config(DEFAULT_KEYMAP);
        // The embedded config must actively set every fixed-default scalar, so
        // this asserts the full resolved state. Adding a Settings field breaks
        // the literal, forcing a matching default entry in config.stcfg.
        assert_eq!(
            Settings::from_config(&config),
            Settings {
                text_proto_log: Some(false),
                log_level: Some("debug".to_string()),
                format_on_save: Some(true),
                search_smart_case: Some(true),
                config_auto_reload: Some(true),
                review_precompute: Some(false),
                theme: Some("ermine_night".to_string()),
                mouse_capture: Some(MouseCapturePolicy::Auto),
                mouse_repeat_buttons: Some(vec![RepeatButton::Back, RepeatButton::Forward]),
                mouse_repeat_delay: Some(500),
                mouse_repeat_interval: Some(40),
                mouse_double_click_interval: Some(500),
                scrolloff: Some(3),
                jump_scrolloff: Some(0),
                editor_line_numbers: Some(LineNumbers::Relative),
                editor_minimap: None,
                editor_minimap_thumb_min_rows: None,
                editor_auto_pairs: Some(true),
                editor_emoji_expansion: None,
                editor_wrap: Some(WrapMode::EditorWidth),
                editor_wrap_column: None,
                ui_tab_bar: Some(TabBarMode::Always),
                ui_inactive_dim: Some(0.14),
                ui_inactive_dim_follows_focus: Some(true),
                ui_modal_dim: Some(0.65),
                ui_modal_scrim: Some(0.45),
                ui_relative_numbers_follow_focus: Some(true),
                ui_pin_hides_hints: None,
                highlight_retention: Some(64),
                session_retention_days: Some(14),
                terminal_shell: None,
                terminal_args: None,
                run_full_terminal: None,
                ssh_program: None,
                mosh_server: None,
                direnv_load: Some(true),
                direnv_reload_on_cd: Some(true),
                direnv_unset_on_exit: Some(false),
                mode_badges: BTreeMap::new(),
                lsp_servers: BTreeMap::new(),
                lsp_server_lists: BTreeMap::new(),
                lsp_commands: BTreeMap::new(),
                lsp_only: BTreeMap::new(),
                lsp_except: BTreeMap::new(),
                lsp_globals: None,
                finder_scopes: BTreeMap::new(),
                finder_default_scope: Some("all".to_string()),
                data_view_open: BTreeMap::new(),
            },
        );
    }

    #[test]
    fn lookup_with_action_args() {
        let config = parse_config("on key { h -> MoveCursor(direction: left, count: 1); }");
        let keymap = Keymap::compile(&config);
        let state = TestState::new();
        let event = key_event(KeyCode::Char('h'), KeyModifiers::NONE);

        let actions = keymap.lookup(&state, &event).expect("should match");
        assert_eq!(actions[0].name, "MoveCursor");
        assert_eq!(actions[0].args.len(), 2);
        assert_eq!(actions[0].args[0].name.as_deref(), Some("direction"));
        assert_eq!(actions[0].args[1].name.as_deref(), Some("count"));
    }

    #[test]
    fn lookup_action_sequence() {
        let config = parse_config("on key { C-k -> [SelectLine(), Comment()]; }");
        let keymap = Keymap::compile(&config);
        let state = TestState::new();
        let event = key_event(KeyCode::Char('k'), KeyModifiers::CONTROL);

        let actions = keymap.lookup(&state, &event).expect("should match");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].name, "SelectLine");
        assert_eq!(actions[1].name, "Comment");
    }

    #[test]
    fn full_keymap_round_trip() {
        let config = parse_config(
            r#"
            on key {
                mode == "normal" {
                    q -> Quit();
                    Escape -> Quit();
                    Space -> SetMode(space);
                }
                mode == "space" {
                    a -> SetMode(space_a);
                    Escape -> SetMode(normal);
                }
                mode == "space_a" {
                    s -> SplitRight();
                    Escape -> SetMode(normal);
                }
            }
            "#,
        );
        let keymap = Keymap::compile(&config);

        let state = TestState::new().set("mode", StateValue::String("normal".into()));
        let actions = keymap
            .lookup(&state, &key_event(KeyCode::Char('q'), KeyModifiers::NONE))
            .expect("should match");
        assert_eq!(actions[0].name, "Quit");

        let actions = keymap
            .lookup(&state, &key_event(KeyCode::Char(' '), KeyModifiers::NONE))
            .expect("should match");
        assert_eq!(actions[0].name, "SetMode");

        let state = TestState::new().set("mode", StateValue::String("space".into()));
        let actions = keymap
            .lookup(&state, &key_event(KeyCode::Char('a'), KeyModifiers::NONE))
            .expect("should match");
        assert_eq!(actions[0].name, "SetMode");

        let state = TestState::new().set("mode", StateValue::String("space_a".into()));
        let actions = keymap
            .lookup(&state, &key_event(KeyCode::Char('s'), KeyModifiers::NONE))
            .expect("should match");
        assert_eq!(actions[0].name, "SplitRight");

        assert!(
            keymap
                .lookup(&state, &key_event(KeyCode::Char('q'), KeyModifiers::NONE))
                .is_none()
        );
    }

    #[test]
    fn ignores_non_key_blocks() {
        let config = parse_config(
            r#"
            on init { font.size = 14; }
            on key { q -> Quit(); }
            "#,
        );
        let keymap = Keymap::compile(&config);
        assert_eq!(keymap.bindings.len(), 1);
    }

    #[test]
    fn display_label_char() {
        let ck = CompiledKey {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.display_label(), "q");
    }

    #[test]
    fn display_label_ctrl() {
        let ck = CompiledKey {
            code: KeyCode::Char('s'),
            modifiers: KeyModifiers::CONTROL,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.display_label(), "C-s");
    }

    #[test]
    fn display_label_named() {
        assert_eq!(
            CompiledKey {
                code: KeyCode::Esc,
                modifiers: KeyModifiers::NONE,
                any_digit: false,
                wheel: None,
                side_button: None,
            }
            .display_label(),
            "Esc"
        );
        assert_eq!(
            CompiledKey {
                code: KeyCode::Char(' '),
                modifiers: KeyModifiers::NONE,
                any_digit: false,
                wheel: None,
                side_button: None,
            }
            .display_label(),
            "Spc"
        );
    }

    #[test]
    fn display_label_backtab() {
        let ck = CompiledKey {
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::NONE,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.display_label(), "S-Tab");
    }

    #[test]
    fn a_platform_modifier_key_labels_by_platform() {
        assert_eq!(
            (
                platform_modifier_label(true),
                platform_modifier_label(false)
            ),
            ("Cmd", "C"),
            "macOS names Cmd and every other platform names Ctrl"
        );

        #[cfg(not(target_os = "macos"))]
        {
            let label = |keys: Vec<Key>| {
                CompiledKey::from_key_part(&KeyPart { keys })
                    .expect("should compile")
                    .display_label()
            };
            assert_eq!(
                (
                    label(vec![Key::Named("Cmd".into()), Key::Char('8')]),
                    label(vec![
                        Key::Char('C'),
                        Key::Named("Cmd".into()),
                        Key::Char('8')
                    ]),
                ),
                ("C-8".to_string(), "C-8".to_string()),
                "a Cmd binding labels as the Ctrl the user presses, named one time"
            );
        }
    }

    #[test]
    fn to_key_token_char() {
        let ck = CompiledKey {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.to_key_token(), "q");
    }

    #[test]
    fn to_key_token_space() {
        let ck = CompiledKey {
            code: KeyCode::Char(' '),
            modifiers: KeyModifiers::NONE,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.to_key_token(), "space");
    }

    #[test]
    fn to_key_token_ctrl() {
        let ck = CompiledKey {
            code: KeyCode::Char('s'),
            modifiers: KeyModifiers::CONTROL,
            any_digit: false,
            wheel: None,
            side_button: None,
        };
        assert_eq!(ck.to_key_token(), "ctrl-s");
    }

    #[test]
    fn active_bindings_returns_matches() {
        let config = parse_config(
            r#"on key {
                mode == "space" {
                    q -> Quit();
                    a -> SetMode(space_a);
                }
                mode == "normal" {
                    j -> MoveDown();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("space".into()));
        let bindings = keymap.active_bindings(&state);

        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].0, "q");
        assert_eq!(bindings[0].1[0].name, "Quit");
        assert_eq!(bindings[1].0, "a");
        assert_eq!(bindings[1].1[0].name, "SetMode");
    }

    #[test]
    fn active_bindings_excludes_non_matching() {
        let config = parse_config(
            r#"on key {
                mode == "space" { q -> Quit(); }
                mode == "normal" { j -> MoveDown(); }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let space = TestState::new().set("mode", StateValue::String("space".into()));
        assert_eq!(keymap.active_bindings(&space).len(), 1);

        let normal = TestState::new().set("mode", StateValue::String("normal".into()));
        assert_eq!(keymap.active_bindings(&normal).len(), 1);

        let insert = TestState::new().set("mode", StateValue::String("insert".into()));
        assert!(keymap.active_bindings(&insert).is_empty());
    }

    #[test]
    fn active_bindings_compound_predicates() {
        let config = parse_config(
            r#"on key {
                mode == "space" && has_selection {
                    d -> Delete();
                }
                mode == "space" {
                    q -> Quit();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let without = TestState::new().set("mode", StateValue::String("space".into()));
        assert_eq!(keymap.active_bindings(&without).len(), 1);
        assert_eq!(keymap.active_bindings(&without)[0].1[0].name, "Quit");

        let with = TestState::new()
            .set("mode", StateValue::String("space".into()))
            .set("has_selection", StateValue::Bool(true));
        assert_eq!(keymap.active_bindings(&with).len(), 2);
    }

    #[test]
    fn scoped_bindings_keeps_only_scoped() {
        let config = parse_config(
            r#"on key {
                ? -> OpenHelp();
                modal == "help" {
                    Escape -> CloseHelp();
                    j -> HelpNext();
                }
                modal && mode == "normal" {
                    k -> ModalGeneric();
                }
                mode == "normal" {
                    q -> Quit();
                    j -> MoveDown();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("modal", StateValue::String("help".into()));

        let scoped: Vec<_> = keymap
            .scoped_bindings(&state, "modal", "help")
            .iter()
            .map(|(k, a, _)| (k.clone(), a[0].name.clone()))
            .collect();
        assert_eq!(
            scoped,
            vec![
                ("Esc".to_string(), "CloseHelp".to_string()),
                ("j".to_string(), "HelpNext".to_string()),
            ],
            "the generic `modal` and bare `mode` bindings must be excluded"
        );
    }

    /// The flag bindings are the active bindings whose guard needs the flag
    /// through `&&`, beside a negated field, and with the label each gives.
    /// A binding under an alternative to the flag, and a key that a flagged
    /// binding outranks, are left out.
    #[test]
    fn flag_bindings_keeps_the_bindings_that_need_the_flag() {
        let config = parse_config(
            r#"on key {
                mode == "normal" {
                    K -> ExtendUp();
                    q -> Quit();
                }
                !modal && mode == "normal" && blame {
                    K -> BlameCard();
                    blame_card {
                        Escape -> BlameCardClose() "close";
                    }
                }
                blame || modal {
                    x -> Other();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("blame", StateValue::Bool(true))
            .set("blame_card", StateValue::Bool(true));

        let flagged: Vec<_> = keymap
            .flag_bindings(&state, "blame")
            .iter()
            .map(|(key, actions, label)| (key.clone(), actions[0].name.clone(), *label))
            .collect();
        assert_eq!(
            flagged,
            vec![
                ("K".to_string(), "BlameCard".to_string(), None),
                (
                    "Esc".to_string(),
                    "BlameCardClose".to_string(),
                    Some("close")
                ),
            ],
        );
    }

    #[test]
    fn scoped_bindings_requires_state_match() {
        let config = parse_config(
            r#"on key {
                modal == "help" && mode == "normal" {
                    Escape -> CloseHelp();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let other_modal = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("modal", StateValue::String("palette".into()));
        assert!(
            keymap
                .scoped_bindings(&other_modal, "modal", "help")
                .is_empty()
        );

        let wrong_mode = TestState::new()
            .set("mode", StateValue::String("insert".into()))
            .set("modal", StateValue::String("help".into()));
        assert!(
            keymap
                .scoped_bindings(&wrong_mode, "modal", "help")
                .is_empty()
        );
    }

    #[test]
    fn scoped_bindings_ignores_unrelated_scope() {
        let config = parse_config(
            r#"on key {
                modal == "palette" {
                    Escape -> ClosePalette();
                }
                modal == "help" {
                    Escape -> CloseHelp();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("modal", StateValue::String("help".into()));

        let scoped: Vec<_> = keymap
            .scoped_bindings(&state, "modal", "help")
            .iter()
            .map(|(_, a, _)| a[0].name.clone())
            .collect();
        assert_eq!(scoped, vec!["CloseHelp".to_string()]);
    }

    #[test]
    fn context_bindings_keeps_chord_entries_and_context_keys() {
        let config = parse_config(
            r#"on key {
                Ctrl-? -> ToggleKeyHints();
                !modal && mode == "normal" {
                    j -> MoveDown();
                    Space -> SetMode(space);
                    i -> SetMode(insert);
                }
                view == "diff" && mode == "normal" {
                    n -> GotoNextChange() "next change";
                }
                token && mode == "normal" {
                    d -> GotoDefinition();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);

        let state = TestState::new()
            .set("mode", StateValue::String("normal".into()))
            .set("view", StateValue::String("diff".into()))
            .set("token", StateValue::Bool(true));

        let listed: Vec<_> = keymap
            .context_bindings(&state, &["normal", "insert"])
            .iter()
            .map(|(k, a, label)| {
                (
                    k.display_label(),
                    a[0].name.clone(),
                    label.map(str::to_owned),
                )
            })
            .collect();
        assert_eq!(
            listed,
            vec![
                ("Spc".to_string(), "SetMode".to_string(), None),
                (
                    "n".to_string(),
                    "GotoNextChange".to_string(),
                    Some("next change".to_string())
                ),
                ("d".to_string(), "GotoDefinition".to_string(), None),
            ],
            "the editor key, the primary-mode entry, and the unguarded toggle stay out, \
             and a labelled key carries its label",
        );
    }

    /// A scoped binding's label rides beside its actions, and a binding with
    /// none carries none.
    #[test]
    fn a_scoped_binding_carries_its_config_label() {
        let config = parse_config(
            r#"on key {
                mode == "space" {
                    p -> OpenFileFinder() "files";
                    q -> Quit();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = TestState::new().set("mode", StateValue::String("space".into()));

        let labels: Vec<_> = keymap
            .scoped_bindings(&state, "mode", "space")
            .into_iter()
            .map(|(key, _, label)| (key, label.map(str::to_owned)))
            .collect();
        assert_eq!(
            labels,
            [
                ("p".to_string(), Some("files".to_string())),
                ("q".to_string(), None)
            ],
        );
    }

    /// A key bound in the state answers alone, and a chord answers with the
    /// key that enters its mode joined to the key inside it. A key that edits
    /// on its way into a mode is no chord, and a wheel notch or a side button
    /// is no key.
    #[test]
    fn key_for_action_follows_one_chord() {
        let config = parse_config(
            r#"on key {
                mode == normal {
                    ? -> OpenHelp();
                    g -> SetMode(goto);
                    Ctrl-w -> SetMode(window);
                    c -> [ChangeSelection(), SetMode(insert)];
                    WheelUp -> ScrollViewUp();
                    MouseBack -> JumpBackward();
                }
                mode == goto {
                    d -> [GotoDefinition(), SetMode(normal)];
                }
                mode == window {
                    v -> SplitRight();
                }
                mode == insert {
                    Enter -> InsertNewline();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));

        let keys = [
            "OpenHelp",
            "GotoDefinition",
            "SplitRight",
            "InsertNewline",
            "ScrollViewUp",
            "JumpBackward",
        ]
        .map(|name| keymap.key_for_action(&normal, name));
        assert_eq!(
            keys,
            [
                Some("?".to_string()),
                Some("gd".to_string()),
                Some("C-w v".to_string()),
                None,
                None,
                None,
            ],
        );
    }

    /// Inside a chord only the mode changes, so a guard on another field still
    /// decides whether the chord's key is bound.
    #[test]
    fn key_for_action_keeps_the_state_inside_a_chord() {
        let config = parse_config(
            r#"on key {
                mode == normal {
                    g -> SetMode(goto);
                }
                mode == goto && lsp {
                    d -> GotoDefinition();
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let state = |lsp| {
            TestState::new()
                .set("mode", StateValue::String("normal".into()))
                .set("lsp", StateValue::Bool(lsp))
        };

        assert_eq!(
            [false, true].map(|lsp| keymap.key_for_action(&state(lsp), "GotoDefinition")),
            [None, Some("gd".to_string())],
        );
    }

    /// The index lists every key of an action in config order, follows chords
    /// two chord keys deep, and names no mode switch and no wheel notch. A
    /// chord key back to a mode the search already opened opens nothing, so
    /// `Escape` in the space mode gives `Undo` no `Spc Esc u`.
    #[test]
    fn keys_by_action_lists_every_key_and_follows_chords_two_deep() {
        let config = parse_config(
            r#"on key {
                mode == normal {
                    u -> Undo();
                    ? -> OpenHelp();
                    F1 -> OpenHelp();
                    Space -> SetMode(space);
                    WheelUp -> ScrollViewUp();
                }
                mode == space {
                    a -> SetMode(pane);
                    p -> OpenFileFinder();
                    Escape -> SetMode(normal);
                }
                mode == pane {
                    h -> [FocusLeft(), SetMode(normal)];
                }
            }"#,
        );
        let keymap = Keymap::compile(&config);
        let normal = TestState::new().set("mode", StateValue::String("normal".into()));

        let labels = |keys: &[&str]| keys.iter().map(|key| key.to_string()).collect::<Vec<_>>();
        assert_eq!(
            keymap.keys_by_action(&normal),
            ActionKeys::from([
                ("Undo".to_string(), labels(&["u"])),
                ("OpenHelp".to_string(), labels(&["?", "F1"])),
                ("OpenFileFinder".to_string(), labels(&["Spc p"])),
                ("FocusLeft".to_string(), labels(&["Spc a h"])),
            ]),
        );
    }
}
