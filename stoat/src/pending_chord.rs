//! The state of a chord the keyboard holds open, and the hints box it shows.
//!
//! A find, a replace, a mark, a surround, a textobject, or a register chord
//! waits on its next char while `Stoat` holds what the chord has read so far,
//! and render lists the chars it takes from the tables here. [`LastMotion`]
//! keeps what a motion read from its keys, so a repeat replays it.

use crate::workspace::diff::{ChangeDir, ChangeUnit};

/// The keys an armed find or till chord takes, each with the label its hint
/// row reads.
///
/// The rows follow the chord's capture in `handle_key`. A char key finds that
/// char, Enter finds a line ending, and Tab finds a tab. The keys match
/// [`REPLACE_HINTS`], but the two chords act differently on those keys, so
/// each keeps its own table.
pub(crate) const FIND_HINTS: &[(&str, &str)] =
    &[("any", "that char"), ("Ret", "line ending"), ("Tab", "tab")];

/// The keys an armed `r` chord takes, each with the label its hint row reads.
///
/// The rows follow the chord's capture in `handle_key`. A char key puts that
/// char in place of each selected char. Enter puts a line ending there, and
/// Tab puts a tab. The Enter row reads `Ret`, the label that the keymap's hint
/// boxes give that key.
pub(crate) const REPLACE_HINTS: &[(&str, &str)] = &[
    ("any", "replace each selected char"),
    ("Ret", "replace with newline"),
    ("Tab", "replace with tab"),
];

/// The chars an armed mark chord takes, each with the label its hint row
/// reads.
///
/// A lowercase letter names a mark in the buffer. An uppercase letter also
/// records the file path, so the mark outlives the buffer. Any other char
/// names a buffer mark too, but the box lists the letters only.
pub(crate) const MARK_HINTS: &[(&str, &str)] = &[("a-z", "buffer mark"), ("A-Z", "global mark")];

/// The chars an armed `m s` chord takes, each with the label its hint row
/// reads.
///
/// The rows follow [`surround_pair_for`] and the chord's Enter arm in
/// `handle_key`. A bracket char wraps the selection in its pair, and any other
/// char wraps it in that char on both sides. The quotes have a row of their
/// own because they are the usual case of that rule. The Enter row reads
/// `Ret`, the label that the keymap's hint boxes give that key.
///
/// The box leaves out the rarer pairs in [`BRACKET_PAIRS`] to stay short.
/// Those chars wrap in their pair too, which the `any` row does not say.
///
/// [`surround_pair_for`]: crate::action_handlers::surround::surround_pair_for
/// [`BRACKET_PAIRS`]: crate::action_handlers::movement::BRACKET_PAIRS
pub(crate) const SURROUND_ADD_HINTS: &[(&str, &str)] = &[
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "quote"),
    ("'", "quote"),
    ("`", "quote"),
    ("Ret", "own line"),
    ("any", "that char both sides"),
];

/// The chars that name an existing pair, each with the label its hint row
/// reads.
///
/// An armed `m r` chord takes one as its first char, and an armed `m d`
/// chord takes one as its only char. `m` names the nearest pair of any type.
/// Every other char names its pair through [`surround_pair_for`], so a quote
/// names a pair of that quote. As in [`SURROUND_ADD_HINTS`], the box leaves
/// out the rarer pairs in [`BRACKET_PAIRS`].
///
/// [`surround_pair_for`]: crate::action_handlers::surround::surround_pair_for
/// [`BRACKET_PAIRS`]: crate::action_handlers::movement::BRACKET_PAIRS
pub(crate) const SURROUND_FROM_HINTS: &[(&str, &str)] = &[
    ("m", "closest pair"),
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "pair"),
    ("'", "pair"),
    ("`", "pair"),
];

/// The chars an armed `m r` chord takes as its second char, each with the
/// label its hint row reads.
///
/// The rows are those of [`SURROUND_ADD_HINTS`] without its `Ret` row, since
/// a key other than a char cancels this stage.
pub(crate) const SURROUND_TO_HINTS: &[(&str, &str)] = &[
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "quote"),
    ("'", "quote"),
    ("`", "quote"),
    ("any", "that char both sides"),
];

/// The type chars an armed textobject chord takes, each with the label its
/// hint row reads.
///
/// The rows follow the type-char match in `find_textobject`. The tree-sitter
/// types are listed whether or not the buffer's grammar answers them, since
/// the chord takes their chars either way. The seven pair chars share the
/// `pair` label, so the hints box folds them into one row.
pub(crate) const TEXTOBJECT_HINTS: &[(&str, &str)] = &[
    ("w", "word"),
    ("W", "WORD"),
    ("p", "paragraph"),
    ("f", "function"),
    ("t", "class"),
    ("a", "parameter"),
    ("c", "comment"),
    ("T", "test"),
    ("e", "entry"),
    ("x", "xml element"),
    ("g", "change"),
    ("m", "closest pair"),
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "pair"),
    ("'", "pair"),
    ("`", "pair"),
];

/// The chars a register chord takes, each with the label its hint row reads.
///
/// The rows follow the arms of [`register_for_char`]. `any` stands for every
/// other char, each of which names a register of its own. The `SelectRegister`
/// chord, the insert-mode `InsertRegister` chord, and the `ReplayMacro` chord
/// share the table. `@`, the register that `Q` records into when no register
/// is selected, falls under the `any` row.
///
/// [`register_for_char`]: crate::action_handlers::yank::register_for_char
pub const REGISTER_HINTS: &[(&str, &str)] = &[
    ("\"", "unnamed"),
    ("+", "system clipboard"),
    ("*", "primary clipboard"),
    ("/", "search"),
    ("_", "blackhole"),
    ("#", "selection index"),
    (".", "selection contents"),
    ("%", "document path"),
    (":", "command"),
    ("any", "named register"),
];

/// The box an armed one-char chord shows while it waits on its char.
///
/// `rows` pairs each char the chord takes with the label its row reads, and
/// chars that share a label fold into one row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChordHints {
    pub(crate) title: &'static str,
    pub(crate) rows: &'static [(&'static str, &'static str)],
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum FindKind {
    NextChar,
    PrevChar,
    TillNextChar,
    TillPrevChar,
}

impl FindKind {
    /// The title of the hints box an armed chord of this kind shows.
    pub(crate) fn hint_title(self) -> &'static str {
        match self {
            FindKind::NextChar => "find next",
            FindKind::PrevChar => "find prev",
            FindKind::TillNextChar => "till next",
            FindKind::TillPrevChar => "till prev",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MarkRequest {
    Set,
    GotoLine,
    GotoExact,
}

impl MarkRequest {
    /// The title of the hints box an armed chord of this request shows.
    pub(crate) fn hint_title(self) -> &'static str {
        match self {
            MarkRequest::Set => "set mark",
            MarkRequest::GotoLine => "goto mark line",
            MarkRequest::GotoExact => "goto mark",
        }
    }
}

/// Two-step capture state for [`surround_replace`]: arms after the action
/// fires, transitions to [`SurroundReplaceStage::AwaitTo`] once the user
/// types the from-char, then back to [`SurroundReplaceStage::Idle`] after
/// the to-char applies the edit.
///
/// [`surround_replace`]: crate::action_handlers::surround::surround_replace
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SurroundReplaceStage {
    #[default]
    Idle,
    AwaitFrom,
    AwaitTo(char),
}

impl SurroundReplaceStage {
    /// The hints box for the char this stage waits on, or `None` while idle.
    pub(crate) fn hints(self) -> Option<ChordHints> {
        match self {
            SurroundReplaceStage::Idle => None,
            SurroundReplaceStage::AwaitFrom => Some(ChordHints {
                title: "replace pair",
                rows: SURROUND_FROM_HINTS,
            }),
            SurroundReplaceStage::AwaitTo(_) => Some(ChordHints {
                title: "replace with",
                rows: SURROUND_TO_HINTS,
            }),
        }
    }
}

/// Around / inside selection mode for the active textobject chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextobjectMode {
    Around,
    Inner,
}

impl TextobjectMode {
    /// The title of the hints box an armed chord of this mode shows.
    pub(crate) fn hint_title(self) -> &'static str {
        match self {
            TextobjectMode::Around => "around",
            TextobjectMode::Inner => "inside",
        }
    }

    pub(crate) fn capture_suffix(self) -> &'static str {
        match self {
            TextobjectMode::Around => "around",
            TextobjectMode::Inner => "inside",
        }
    }
}

/// A motion `RepeatLastMotion` (Alt-.) plays back.
///
/// Each variant carries what its handler reads from the keypress, so a replay
/// repeats the motion the user made. That is the count for the motions that
/// take one, since the count does not outlive the keypress.
///
/// A find and a parent-node step also keep the extend flag they ran with, as
/// their Helix counterparts do. The other motions that extend in select mode
/// read the mode when they replay, so a replay in select mode extends where the
/// first press moved.
///
/// Only motions worth stepping through repeatedly are recorded. A motion that
/// records nothing leaves the previous one in place, which is what makes Alt-.
/// after an unrecorded key repeat the last motion rather than do nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LastMotion {
    Find {
        kind: FindKind,
        ch: char,
        count: u32,
        extend: bool,
    },
    /// The same find aimed at a line ending rather than a character. Nothing
    /// names the target in advance, since one line ends in LF where the next
    /// ends in CRLF, so there is no char to carry.
    FindLineEnding {
        kind: FindKind,
        count: u32,
        extend: bool,
    },
    Paragraph {
        dir: ParaDir,
        count: u32,
    },
    Change {
        dir: ChangeDir,
        count: u32,
        unit: ChangeUnit,
    },
    Diagnostic {
        dir: DiagnosticDirection,
    },
    TsSibling {
        dir: SiblingDir,
    },
    ParentBound {
        bound: NodeBound,
        extend: bool,
    },
    TsObject {
        kind: NavKind,
        dir: NavDirection,
        count: u32,
    },
    ExpandSelection,
    ShrinkSelection,
    SelectAllSiblings,
    SelectAllChildren,
    /// The `mi`/`ma` chord, whose mode and type char come from two keypresses.
    /// All three ride along so a replay repeats the chord rather than stopping
    /// to read the char again.
    TextObject {
        mode: TextobjectMode,
        ch: char,
        count: usize,
    },
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum ParaDir {
    Next,
    Prev,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum SiblingDir {
    Next,
    Prev,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum NodeBound {
    Start,
    End,
}

/// Which diagnostic [`goto_diagnostic`] goes to.
///
/// `Next` and `Prev` search out from the cursor's byte offset and stop rather
/// than wrapping when the search exhausts. `First` and `Last` take the ends of
/// the sorted list and ignore the cursor.
///
/// [`goto_diagnostic`]: crate::action_handlers::lsp::goto_diagnostic
#[derive(Debug, Clone, Copy)]
pub(crate) enum DiagnosticDirection {
    Next,
    Prev,
    First,
    Last,
}

/// Object kinds the unimpaired menu steps between.
///
/// Each names a capture prefix in a language's textobjects query. A language
/// whose query lacks one answers no matches, so its motion is a no-op there
/// rather than an error.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NavKind {
    Function,
    Class,
    Parameter,
    Comment,
    Test,
    Entry,
    XmlElement,
}

impl NavKind {
    pub(crate) fn capture_name(self) -> &'static str {
        match self {
            NavKind::Function => "function.around",
            NavKind::Class => "class.around",
            NavKind::Parameter => "parameter.around",
            NavKind::Comment => "comment.around",
            NavKind::Test => "test.around",
            NavKind::Entry => "entry.around",
            NavKind::XmlElement => "xml-element.around",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NavDirection {
    Next,
    Prev,
}
