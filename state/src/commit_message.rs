use crate::{
    agent_ipc::BridgeOutcome,
    commit_context::{CommitContext, ContextFile, FileSide, TraySelection},
    host::StagedKind,
    theme::scope,
};
use std::{fmt::Write, path::PathBuf};
use stoat_text::Rope;
use tokio::sync::mpsc::UnboundedReceiver;

/// The name of the language of git's message files, whose buffers draw the
/// rulers at [`SUBJECT_LIMIT`] and [`BODY_LIMIT`].
pub const LANGUAGE: &str = "git-commit";

/// The cells a commit's subject should fit in, git's convention for a
/// one-line log.
pub const SUBJECT_LIMIT: u16 = 50;

/// The cells no line of a commit message should pass, so a log that indents
/// the message by four still fits 80 columns.
pub const BODY_LIMIT: u16 = 72;

/// The repository's commit message file and the commit it feeds.
///
/// A COMMIT_EDITMSG buffer carries one from the moment the file opens to the
/// moment the commit lands. A commit the repository refuses writes the message
/// back and opens the file again with the same draft.
pub struct CommitDraft {
    /// The working tree of the repository the commit goes into.
    pub workdir: PathBuf,
    /// The repository's COMMIT_EDITMSG.
    pub path: PathBuf,
    /// The staged changes, which the template lists.
    pub staged: Vec<StagedChange>,
    /// The branch HEAD is on, which the template names, or `None` for a
    /// detached HEAD.
    pub branch: Option<String>,
    /// The message amends HEAD with the index, in place of a commit on top of
    /// HEAD.
    pub amend: bool,
    /// The commit ends a merge in progress, which makes the merged branch's
    /// tip its second parent.
    pub merge: bool,
}

/// The commit that a held COMMIT_EDITMSG buffer lands when it leaves the
/// editor.
///
/// The editor bridge sends how the buffer left. A clean close commits what the
/// file holds, and a close over unsaved edits commits nothing, as git does when
/// its editor exits.
pub struct CommitWait {
    pub draft: CommitDraft,
    pub outcome: UnboundedReceiver<BridgeOutcome>,
    /// The repository facts the tray shows beside the message, or `None` until
    /// the first read lands.
    pub context: Option<CommitContext>,
    /// The workspace's change epoch at the last queued read of
    /// [`Self::context`], which tells [`crate::commit_context::pump`]
    /// that the repository moved since.
    pub(crate) context_stamp: u64,
    /// Where the tray's keys and selected file row stand, kept across reads of
    /// [`Self::context`].
    pub tray: TraySelection,
}

impl CommitWait {
    /// A wait on `draft`'s commit, whose context is still to read.
    pub fn new(draft: CommitDraft, outcome: UnboundedReceiver<BridgeOutcome>) -> Self {
        Self {
            draft,
            outcome,
            context: None,
            context_stamp: 0,
            tray: TraySelection::default(),
        }
    }

    /// Show `context`, with the tray's selection kept on its file.
    ///
    /// A selected left-out file missing from `context` gives the selection to
    /// the left-out row in its place, and any other missing row holds the index
    /// unless the rows end before it.
    pub fn land_context(&mut self, context: CommitContext) {
        let anchor = self
            .selected_file()
            .map(|(side, file)| (side, file.path.clone()));
        let staged = self
            .context
            .as_ref()
            .map_or(0, |context| context.staged.len());
        let within = self.tray.selected.saturating_sub(staged);
        let kept = anchor.as_ref().and_then(|(side, path)| {
            context
                .file_rows()
                .position(|(row, file)| row == *side && file.path == *path)
        });
        let in_place = match anchor {
            Some((FileSide::LeftOut, _)) => context
                .left_out
                .len()
                .checked_sub(1)
                .map(|last| context.staged.len() + within.min(last)),
            _ => None,
        };

        self.context = Some(context);
        match kept.or(in_place) {
            Some(index) => self.tray.selected = index,
            None => self.step_tray(0),
        }
    }

    /// Move the tray's selection `delta` file rows, stopping at the first and
    /// the last row.
    pub fn step_tray(&mut self, delta: isize) {
        let rows = self
            .context
            .as_ref()
            .map_or(0, |context| context.file_rows().count());
        self.tray.step(delta, rows);
    }

    /// Move the first commit the tray draws `delta` rows in a window of
    /// `window` rows, stopping at the newest commit and where the window ends
    /// on the last.
    pub fn scroll_recent(&mut self, delta: isize, window: usize) {
        let commits = self
            .context
            .as_ref()
            .map_or(0, |context| context.recent.len());
        self.tray.scroll_recent(delta, commits, window);
    }

    /// The tray's selected file row and the list it sits in, or `None` before
    /// the first read lands and for a context with no file row.
    pub fn selected_file(&self) -> Option<(FileSide, &ContextFile)> {
        self.context.as_ref()?.file_rows().nth(self.tray.selected)
    }
}

/// One staged change as git lists it under `Changes to be committed:`.
pub struct StagedChange {
    pub kind: StagedKind,
    /// The changed path, relative to the working tree.
    pub path: PathBuf,
    /// The path a rename moved from, relative to the working tree.
    pub from: Option<PathBuf>,
}

/// How a commit subject's length stands against git's two conventions.
///
/// A subject that fits [`SUBJECT_LIMIT`] reads whole in a one-line log. A
/// longer one still keeps within [`BODY_LIMIT`], the width no line of the
/// message should pass, and one past that breaks both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubjectBand {
    /// At most [`SUBJECT_LIMIT`] cells.
    Fits,
    /// Past [`SUBJECT_LIMIT`] and at most [`BODY_LIMIT`] cells.
    Long,
    /// Past [`BODY_LIMIT`] cells.
    Over,
}

impl SubjectBand {
    /// The band of a subject `cells` wide.
    pub fn of(cells: u32) -> Self {
        if cells <= u32::from(SUBJECT_LIMIT) {
            Self::Fits
        } else if cells <= u32::from(BODY_LIMIT) {
            Self::Long
        } else {
            Self::Over
        }
    }

    /// The scope whose foreground colors a subject count in this band.
    ///
    /// The bands borrow the badge scopes, so a theme colors the count green,
    /// amber, and red as it colors a complete, an active, and a failed badge.
    pub fn scope(self) -> &'static str {
        match self {
            Self::Fits => scope::UI_BADGE_COMPLETE,
            Self::Long => scope::UI_BADGE_ACTIVE,
            Self::Over => scope::UI_BADGE_ERROR,
        }
    }
}

/// The text git writes to COMMIT_EDITMSG before it opens the editor.
///
/// A non-empty `message` comes first, then a blank line and git's comment
/// block, which names `branch` and lists each of `staged` under git's label for
/// its kind. An empty `message` leaves the first line blank, where the reader
/// types.
pub fn template(message: &str, branch: Option<&str>, staged: &[StagedChange]) -> String {
    let mut text = String::new();
    if !message.is_empty() {
        text.push_str(message);
        text.push('\n');
    }
    text.push_str(
        "\n# Please enter the commit message for your changes. Lines starting\n\
         # with '#' will be ignored, and an empty message aborts the commit.\n\
         #\n",
    );
    match branch {
        Some(branch) => {
            let _ = writeln!(text, "# On branch {branch}");
        },
        None => text.push_str("# Not currently on any branch.\n"),
    }
    text.push_str("# Changes to be committed:\n");
    for change in staged {
        let label = match change.kind {
            StagedKind::Added => "new file:",
            StagedKind::Modified => "modified:",
            StagedKind::Deleted => "deleted:",
            StagedKind::Renamed => "renamed:",
        };
        // Git pads the label to twelve columns, so the paths line up.
        let _ = write!(text, "#\t{label:<12}");
        if let Some(from) = &change.from {
            let _ = write!(text, "{} -> ", from.display());
        }
        let _ = writeln!(text, "{}", change.path.display());
    }
    text.push_str("#\n");
    text
}

/// The commit message that `text` holds, cleaned as git's `--cleanup=strip`
/// cleans it.
///
/// Comment lines go, each line loses its trailing whitespace, runs of blank
/// lines collapse to one, and the blank lines at both ends go. The result has
/// no trailing newline, so a text of comments alone cleans to nothing.
pub fn cleanup(text: &str) -> String {
    let mut message = String::new();
    let mut blank_before = false;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let line = line.trim_end();
        if line.is_empty() {
            blank_before = !message.is_empty();
            continue;
        }

        if blank_before {
            message.push_str("\n\n");
        } else if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(line);
        blank_before = false;
    }
    message
}

/// The display cells of a commit message's subject, the first line of `rope`.
///
/// The subject is line 1 whatever it holds, so a message that opens on a
/// blank line counts 0. A wide character counts two and a combining mark
/// none, so the count passes [`SUBJECT_LIMIT`] where the text crosses the
/// ruler after that column. A tab counts one, though a pane draws it to its
/// next stop, so a subject with a tab reaches the ruler before its count does.
///
/// The count seeks the rope's tree instead of walking the line, so a long
/// subject costs what a short one does.
pub fn subject_cells(rope: &Rope) -> u32 {
    rope.offset_to_cells(rope.row_byte_range(0).end)
}

/// The label of a subject `cells` wide, read against [`SUBJECT_LIMIT`] as
/// `49 / 50`.
pub fn subject_label(cells: u32) -> String {
    format!("{cells} / {SUBJECT_LIMIT}")
}

#[cfg(test)]
mod tests {
    use super::{
        CommitDraft, CommitWait, LANGUAGE, StagedChange, SubjectBand, cleanup, subject_cells,
        subject_label, template,
    };
    use crate::{
        commit_context::{CommitContext, ContextFile, FileSide, KindTag, TraySelection},
        host::StagedKind,
    };
    use std::path::{Path, PathBuf};
    use stoat_language::LanguageRegistry;
    use stoat_text::Rope;
    use tokio::sync::mpsc;

    fn change(kind: StagedKind, path: &str) -> StagedChange {
        StagedChange {
            kind,
            path: path.into(),
            from: None,
        }
    }

    /// The language a commit message buffer draws its rulers by is the one
    /// the standard registry gives git's message file.
    #[test]
    fn the_language_constant_names_the_message_files_language() {
        assert_eq!(
            LanguageRegistry::standard()
                .for_path(Path::new("COMMIT_EDITMSG"))
                .map(|language| language.name),
            Some(LANGUAGE),
        );
    }

    #[test]
    fn the_template_names_the_branch_and_labels_each_staged_change() {
        let staged = [
            change(StagedKind::Modified, "a.rs"),
            change(StagedKind::Added, "b.rs"),
            change(StagedKind::Deleted, "c.rs"),
            StagedChange {
                from: Some("d.rs".into()),
                ..change(StagedKind::Renamed, "e.rs")
            },
        ];
        assert_eq!(
            template("", Some("main"), &staged),
            "\n# Please enter the commit message for your changes. Lines starting\n\
             # with '#' will be ignored, and an empty message aborts the commit.\n\
             #\n# On branch main\n# Changes to be committed:\n\
             #\tmodified:   a.rs\n#\tnew file:   b.rs\n#\tdeleted:    c.rs\n\
             #\trenamed:    d.rs -> e.rs\n#\n",
        );
    }

    /// The git-commit grammar reads the whole template with no error, so its
    /// comment block paints as comments and each staged path as a path.
    #[test]
    fn the_template_highlights_as_a_git_commit_message() {
        let text = template(
            "feat: x",
            Some("main"),
            &[change(StagedKind::Modified, "a.rs")],
        );
        let registry = LanguageRegistry::standard();
        let lang = registry
            .for_path(Path::new("COMMIT_EDITMSG"))
            .expect("the git-commit language");
        let tree = stoat_language::parse(&lang, &text, None).expect("a tree");
        let spans = stoat_language::extract_highlights(&lang, &tree, &text);
        let captured = |fragment: &str| {
            let start = text.find(fragment)?;
            let span = spans
                .iter()
                .rev()
                .find(|span| span.byte_range == (start..start + fragment.len()))?;
            let names = lang.highlight_capture_names();
            names.get(span.capture_index as usize).copied()
        };
        assert_eq!(
            (
                tree.root_node().has_error(),
                ["feat: x", "main", "a.rs"].map(captured)
            ),
            (
                false,
                [Some("title.markup"), Some("constant"), Some("string")]
            ),
        );
    }

    #[test]
    fn a_message_sits_above_a_blank_line_and_a_detached_head_has_no_branch() {
        assert_eq!(
            template("two", None, &[]),
            "two\n\n# Please enter the commit message for your changes. Lines starting\n\
             # with '#' will be ignored, and an empty message aborts the commit.\n\
             #\n# Not currently on any branch.\n# Changes to be committed:\n#\n",
        );
    }

    #[test]
    fn cleanup_drops_comments_trailing_space_and_extra_blank_lines() {
        assert_eq!(
            [
                cleanup(&template(
                    "",
                    Some("main"),
                    &[change(StagedKind::Modified, "a.rs")]
                )),
                cleanup("feat: x\n\n\n# note\nbody  \n\n"),
                cleanup("\n  \nfeat: x"),
            ],
            ["", "feat: x\n\nbody", "feat: x"],
        );
    }

    /// Line 1 counts in cells. A wide character counts two, a combining mark
    /// none, a tab one, and a blank first line counts 0.
    #[test]
    fn the_subject_counts_line_one_in_cells() {
        assert_eq!(
            [
                "",
                "\n# note\n",
                "feat: x\n\nbody\n",
                "fix: \u{4e16}\u{754c}e\u{301}\tx\nbody",
            ]
            .map(|text| subject_cells(&Rope::from(text))),
            [0, 0, 7, 12],
        );
    }

    #[test]
    fn the_band_turns_after_50_and_after_72() {
        assert_eq!(
            [0, 50, 51, 72, 73].map(SubjectBand::of),
            [
                SubjectBand::Fits,
                SubjectBand::Fits,
                SubjectBand::Long,
                SubjectBand::Long,
                SubjectBand::Over,
            ],
        );
    }

    #[test]
    fn each_band_names_its_scope_and_the_label_reads_against_50() {
        assert_eq!(
            (
                [SubjectBand::Fits, SubjectBand::Long, SubjectBand::Over].map(SubjectBand::scope),
                subject_label(49),
            ),
            (
                ["ui.badge.complete", "ui.badge.active", "ui.badge.error"],
                "49 / 50".to_string(),
            ),
        );
    }

    /// A wait on a draft under `/repo` with no staged change, whose context is
    /// still to read.
    fn wait() -> CommitWait {
        let draft = CommitDraft {
            workdir: "/repo".into(),
            path: "/repo/.git/COMMIT_EDITMSG".into(),
            staged: Vec::new(),
            branch: None,
            amend: false,
            merge: false,
        };
        CommitWait::new(draft, mpsc::unbounded_channel().1)
    }

    /// A context of `n` staged files, from `f0.rs` on.
    fn files(n: usize) -> CommitContext {
        CommitContext {
            staged: (0..n)
                .map(|i| ContextFile {
                    path: format!("f{i}.rs").into(),
                    tag: KindTag::Modified,
                    added: 0,
                    deleted: 0,
                })
                .collect(),
            ..CommitContext::default()
        }
    }

    /// A read with fewer rows pulls the selection back onto its last row and
    /// leaves the tray's focus as it was.
    #[test]
    fn a_read_with_fewer_rows_holds_the_selection_on_the_last() {
        let mut wait = wait();
        wait.land_context(files(3));
        wait.tray.focused = true;
        wait.step_tray(2);
        let selected = |wait: &CommitWait| {
            wait.selected_file()
                .map(|(side, file)| (side, file.path.clone()))
        };
        let stepped = selected(&wait);
        wait.land_context(files(1));

        assert_eq!(
            (stepped, wait.tray, selected(&wait)),
            (
                Some((FileSide::Staged, PathBuf::from("f2.rs"))),
                TraySelection {
                    focused: true,
                    selected: 0,
                    recent_scroll: 0,
                },
                Some((FileSide::Staged, PathBuf::from("f0.rs")))
            ),
        );
    }

    #[test]
    fn a_draft_with_no_context_selects_no_file() {
        let mut wait = wait();
        wait.step_tray(1);
        assert_eq!(
            (wait.tray, wait.selected_file()),
            (TraySelection::default(), None)
        );
    }

    /// A context of the `staged` and the `left_out` files, each a
    /// modification.
    fn split(staged: &[&str], left_out: &[&str]) -> CommitContext {
        let files = |names: &[&str]| {
            names
                .iter()
                .map(|name| ContextFile {
                    path: (*name).into(),
                    tag: KindTag::Modified,
                    added: 0,
                    deleted: 0,
                })
                .collect()
        };
        CommitContext {
            staged: files(staged),
            left_out: files(left_out),
            ..CommitContext::default()
        }
    }

    /// The selected file's side and path.
    fn selected(wait: &CommitWait) -> Option<(FileSide, PathBuf)> {
        wait.selected_file()
            .map(|(side, file)| (side, file.path.clone()))
    }

    /// A staged left-out file gives the selection to the left-out row that
    /// stands in its place, the last one where it stood last, and a read with
    /// nothing left out pulls the selection back onto the last staged row.
    #[test]
    fn a_staged_left_out_file_gives_the_selection_to_the_row_in_its_place() {
        let mut wait = wait();
        wait.land_context(split(&["a"], &["b", "c", "d", "e"]));
        wait.step_tray(2);
        let mut walk = vec![selected(&wait)];
        for (staged, left_out) in [
            (&["a", "c"][..], &["b", "d", "e"][..]),
            (&["a", "c", "d"], &["b", "e"]),
            (&["a", "c", "d", "e"], &["b"]),
            (&["a", "b", "c", "d", "e"], &[]),
        ] {
            wait.land_context(split(staged, left_out));
            walk.push(selected(&wait));
        }
        let file = |side, path: &str| Some((side, PathBuf::from(path)));

        assert_eq!(
            walk,
            [
                file(FileSide::LeftOut, "c"),
                file(FileSide::LeftOut, "d"),
                file(FileSide::LeftOut, "e"),
                file(FileSide::LeftOut, "b"),
                file(FileSide::Staged, "e"),
            ],
            "c selected, then c, d, e, and b staged in turn",
        );
    }

    /// A read that adds a file above the selected one keeps the selection on
    /// its file, one row on, rather than on the row in its place.
    #[test]
    fn a_reordered_read_keeps_the_selection_on_its_file() {
        let mut wait = wait();
        wait.land_context(split(&["a"], &["c", "d"]));
        wait.step_tray(2);
        let before = (wait.tray.selected, selected(&wait));
        wait.land_context(split(&["a"], &["b", "c", "d"]));
        let d = Some((FileSide::LeftOut, PathBuf::from("d")));

        assert_eq!(
            (before, (wait.tray.selected, selected(&wait))),
            ((2, d.clone()), (3, d)),
        );
    }

    /// A selected staged file missing from a read holds the selection at its
    /// index, on the staged row that takes its place.
    #[test]
    fn a_missing_staged_row_holds_the_index() {
        let mut wait = wait();
        wait.land_context(split(&["a", "b", "c"], &["d"]));
        wait.land_context(split(&["b", "c"], &["d"]));

        assert_eq!(
            selected(&wait),
            Some((FileSide::Staged, PathBuf::from("b")))
        );
    }
}
