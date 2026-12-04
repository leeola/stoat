//! The git status modal's stack, every listed file in one read-only diff.
//!
//! The modal's right side reads the files its sections list as one scroll in
//! list order, as a changes view stacks the files of a diff. A staged file
//! diffs HEAD against the index, an unstaged file the index against the
//! working tree, and an untracked file shows whole.
//!
//! [`StatusStack::build`] reads no editor state, so the panel builds the stack
//! on the blocking pool once per model read.

use super::{PatchSide, RowKind, SectionKind};
use crate::{
    commit_preview::{self, PreviewHighlights},
    display_map::FoldScope,
    review::{self, ReviewFileInput},
    review_session::{DiffDocument, ReviewChunkId},
};
use std::{
    path::{Path, PathBuf},
    slice,
    sync::Arc,
};
use stoat_language::LanguageRegistry;

/// The unchanged lines a hunk of the stack shows on each side of its changes,
/// the context a changes view shows.
pub const STACK_CONTEXT: u32 = 3;

/// The unchanged lines a hunk of the files view shows on each side of its
/// changes, which has the room of a pane for one file.
pub const FILE_CONTEXT: u32 = 5;

/// The longest side the stack diffs, in bytes.
///
/// A longer side reads as too large to show. Its diff would hold the build for
/// seconds, and its rows would bury every file after it.
pub const STACK_SIDE_MAX_BYTES: usize = 1 << 20;

/// One side of a listed file, as the stack reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SideText {
    Text(String),
    /// A side git holds as binary, which has no lines to show.
    Binary,
    /// A side too large to read whole.
    TooLarge,
}

/// One listed file the stack shows, with the two sides its section compares.
#[derive(Clone, Debug)]
pub struct StackEntry {
    /// The file's path from the repository's root.
    pub rel: PathBuf,
    pub section: SectionKind,
    pub kind: RowKind,
    /// What `base` and `new` hold, such as HEAD and the index.
    pub sides: (PatchSide, PatchSide),
    pub base: SideText,
    pub new: SideText,
}

/// Why a file of the stack shows a note where its hunks would stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackNote {
    /// Its two sides hold the same text.
    Unchanged,
    /// A side is binary.
    Binary,
    /// A side is longer than [`STACK_SIDE_MAX_BYTES`].
    TooLarge,
}

impl StackNote {
    /// The note as its row reads it.
    pub fn text(self) -> &'static str {
        match self {
            Self::Unchanged => "no changes",
            Self::Binary => "binary file",
            Self::TooLarge => "too large to show",
        }
    }
}

/// What the stack holds of one file beyond the document's diff of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackFile {
    pub section: SectionKind,
    pub kind: RowKind,
    /// What the file's base and new side hold, such as HEAD and the index.
    pub sides: (PatchSide, PatchSide),
    /// The lines the diff adds, as the file's header counts them.
    pub added: u32,
    /// The lines the diff removes, as the file's header counts them.
    pub removed: u32,
    /// The lines of the new side, which an untracked file's header counts.
    pub lines: u32,
    pub note: Option<StackNote>,
}

/// One row of the stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackRow {
    /// The File Header of file `file`.
    Header { file: usize },
    /// The Fold Row over `hidden` unchanged lines of file `file`.
    ///
    /// `first` is the new side's 1-based line the hidden run starts at. A fold
    /// before a hunk carries that hunk's Scope, and the fold after a file's
    /// last hunk carries none.
    Fold {
        file: usize,
        hidden: u32,
        first: u32,
        scope: Option<Arc<FoldScope>>,
    },
    /// Row `row` of the hunk of chunk `chunk`, a context line or a changed
    /// pair of lines side by side.
    Line {
        file: usize,
        chunk: ReviewChunkId,
        row: usize,
    },
    /// The note that stands where the hunks of file `file` would.
    Note { file: usize, note: StackNote },
}

/// Every listed file in one read-only diff, and the rows that show it.
pub struct StatusStack {
    /// One file per entry the stack was built from, in entry order.
    pub document: DiffDocument,
    /// What the stack holds of each file, parallel to `document.files`.
    pub files: Vec<StackFile>,
    pub rows: Vec<StackRow>,
    /// The row of each file's header, by file.
    pub headers: Vec<usize>,
    /// The digits a line number takes, which are those of the largest line
    /// number of either side of any file, and at least 4.
    pub digits: u16,
}

/// The rows of a stack that a scroll shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackWindow {
    /// The first row shown.
    pub scroll: usize,
    /// The files whose File Header stands above the first row shown, which
    /// the row over a window off the stack's top counts.
    pub above: usize,
    /// The stack rows the pane shows under the row over a window off the
    /// stack's top, or over the whole pane at the top. A pane at Preview
    /// Scale shows scaled rows.
    pub body_rows: u16,
}

impl StatusStack {
    /// Diff each of `entries` and lay out the stack's rows, in entry order.
    ///
    /// Each file diffs alone with `context` unchanged lines around a change. A
    /// staged file and an unstaged one compare different pairs of sides, so a
    /// pass that sought moves across files would pair a line of the index with
    /// a line of HEAD. A file with a binary side, a side too large to diff, or
    /// two equal sides keeps its place in the stack with a note and no hunk.
    ///
    /// Each hunk carries the Scope of its first change, and with `highlights`
    /// both sides of every file carry their syntax colors. This parses every
    /// side it diffs and reads no editor state, so it runs on the blocking
    /// pool.
    pub fn build(
        langs: &LanguageRegistry,
        workdir: &Path,
        entries: Vec<StackEntry>,
        context: u32,
        highlights: Option<&PreviewHighlights>,
    ) -> Self {
        let mut document = DiffDocument::default();
        let mut files = Vec::with_capacity(entries.len());
        for entry in entries {
            let note = entry_note(&entry.base, &entry.new);
            let lines = match &entry.new {
                SideText::Text(text) => u32::try_from(text.lines().count()).unwrap_or(u32::MAX),
                SideText::Binary | SideText::TooLarge => 0,
            };
            let path = workdir.join(&entry.rel);
            let input = ReviewFileInput {
                language: langs.for_path(&path),
                rel_path: entry.rel.display().to_string(),
                path,
                base_text: Arc::new(shown_text(entry.base)),
                buffer_text: Arc::new(shown_text(entry.new)),
            };
            let hunks = match note {
                Some(_) => Vec::new(),
                None => {
                    let memo = document.tree_cache.clone();
                    review::extract_review_hunks_changeset(
                        slice::from_ref(&input),
                        context,
                        Some(&memo),
                    )
                    .pop()
                    .unwrap_or_default()
                },
            };
            document.add_files_with_hunks(vec![input], vec![hunks]);
            files.push(StackFile {
                section: entry.section,
                kind: entry.kind,
                sides: entry.sides,
                added: 0,
                removed: 0,
                lines,
                note,
            });
        }

        commit_preview::attach_chunk_scopes(&mut document);
        if let Some(highlights) = highlights {
            highlights.attach(&mut document);
        }
        for (index, file) in files.iter_mut().enumerate() {
            let stats = commit_preview::file_stats(&document, index);
            file.added = stats.added;
            file.removed = stats.removed;
        }

        let (rows, headers) = stack_rows(&document, &files);
        let digits = line_digits(&document);
        Self {
            document,
            files,
            rows,
            headers,
            digits,
        }
    }

    /// The window that shows the stack from row `want` in a pane `height`
    /// grid rows tall at the grid's cell.
    ///
    /// See also:
    /// - [`Self::window_over`] for where the scroll stops and the row over the stack.
    pub fn window(&self, want: usize, height: u16) -> StackWindow {
        self.window_over(want, StackRows::grid(height))
    }

    /// The window that shows the stack from row `want` in a pane that shows
    /// `rows`.
    ///
    /// The scroll stops at the later of the row that fills the last page and
    /// the last file's header, so that header can always reach the top.
    ///
    /// A window off the stack's top gives the pane's first row to the row that
    /// counts the files above it, so its body shows `rows.under` and its last
    /// page is shorter. Whether the window leaves the top is judged on the
    /// whole pane, so the row it gives never brings it back to the top.
    pub fn window_over(&self, want: usize, rows: StackRows) -> StackWindow {
        let last_header = self.headers.last().copied().unwrap_or(0);
        let stop = |rows: u16| {
            let last_page = self.rows.len().saturating_sub(usize::from(rows));
            last_page.max(last_header)
        };
        let hidden = want.min(stop(rows.whole)) > 0;
        let body_rows = if hidden { rows.under } else { rows.whole };
        let scroll = want.min(stop(body_rows));

        StackWindow {
            scroll,
            above: self.headers.partition_point(|&header| header < scroll),
            body_rows,
        }
    }

    /// The window that shows a stack of one file from row `want` in a pane
    /// `height` rows tall.
    ///
    /// The scroll stops at the row that fills the last page. A stack of one
    /// file keeps no row for a count of the files above it, so the window
    /// takes the whole pane.
    pub fn page_window(&self, want: usize, height: u16) -> StackWindow {
        StackWindow {
            scroll: want.min(self.rows.len().saturating_sub(usize::from(height))),
            above: 0,
            body_rows: height,
        }
    }

    /// The file whose rows hold row `row`, the last one whose header stands
    /// at or above it.
    pub fn file_at(&self, row: usize) -> usize {
        self.headers
            .partition_point(|&header| header <= row)
            .saturating_sub(1)
    }
}

/// The stack rows a pane shows over its whole height and under the row that
/// counts the files above.
///
/// A pane at the grid's cell shows a stack row per grid row. A pane at
/// Preview Scale shows the scaled rows its pixels hold, while the row over the
/// stack keeps a grid row, so the rows under it can be fewer by more than one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackRows {
    /// The rows of the whole pane, which a window at the stack's top shows.
    pub whole: u16,
    /// The rows under the row over a window off the stack's top.
    pub under: u16,
}

impl StackRows {
    /// The rows of a pane `height` grid rows tall at the grid's cell.
    ///
    /// The row over the stack takes one of them in a pane over one row tall,
    /// and a pane one row tall keeps its row for the stack.
    pub fn grid(height: u16) -> Self {
        Self {
            whole: height,
            under: height - u16::from(height > 1),
        }
    }
}

/// The note a file with sides `base` and `new` shows where its hunks would
/// stand, or `None` for a file the stack diffs.
///
/// A binary side wins over a side too large to diff, and both over two equal
/// sides, since an equal pair can only be judged on text the stack reads.
fn entry_note(base: &SideText, new: &SideText) -> Option<StackNote> {
    let sides = [base, new];
    if sides.contains(&&SideText::Binary) {
        return Some(StackNote::Binary);
    }
    let too_large = |side: &&SideText| match side {
        SideText::Text(text) => text.len() > STACK_SIDE_MAX_BYTES,
        SideText::TooLarge => true,
        SideText::Binary => false,
    };
    if sides.iter().any(too_large) {
        return Some(StackNote::TooLarge);
    }
    (base == new).then_some(StackNote::Unchanged)
}

/// The text a side gives the stack's document, empty for a side the stack
/// does not show.
///
/// A binary side, a side too large to read, and a text past
/// [`STACK_SIDE_MAX_BYTES`] join empty, so the passes that parse each side
/// for its Scope and its colors skip text no row shows.
fn shown_text(side: SideText) -> String {
    match side {
        SideText::Text(text) if text.len() <= STACK_SIDE_MAX_BYTES => text,
        SideText::Text(_) | SideText::Binary | SideText::TooLarge => String::new(),
    }
}

/// The rows of a stack over `doc`, whose files `files` describe, and the row
/// of each file's header.
///
/// Each file opens with its header, and a noted file follows it with its
/// note alone. A fold goes before each hunk that unchanged lines part from
/// the file's top or from the hunk before it, and after the last hunk when
/// lines remain below it, so a file opens and closes on a fold, as the files
/// view draws one. An untracked file is one hunk of every line, so it takes
/// no fold.
fn stack_rows(doc: &DiffDocument, files: &[StackFile]) -> (Vec<StackRow>, Vec<usize>) {
    let mut rows = Vec::new();
    let mut headers = Vec::with_capacity(files.len());
    for (file, (entry, stack_file)) in doc.files.iter().zip(files).enumerate() {
        headers.push(rows.len());
        rows.push(StackRow::Header { file });
        if let Some(note) = stack_file.note {
            rows.push(StackRow::Note { file, note });
            continue;
        }

        // The last new-side line that a hunk before this one shows.
        let mut shown = 0;
        for &chunk in &entry.chunks {
            let Some(review_chunk) = doc.chunks.get(&chunk) else {
                continue;
            };
            let new_lines = || {
                review_chunk
                    .hunk
                    .rows
                    .iter()
                    .filter_map(commit_preview::new_line)
            };
            if let Some(start) = new_lines().min().filter(|&start| start > shown + 1) {
                rows.push(StackRow::Fold {
                    file,
                    hidden: start - shown - 1,
                    first: shown + 1,
                    scope: review_chunk.scope.clone(),
                });
            }
            shown = new_lines().max().unwrap_or(shown);
            let lines =
                (0..review_chunk.hunk.rows.len()).map(|row| StackRow::Line { file, chunk, row });
            rows.extend(lines);
        }
        if stack_file.lines > shown {
            rows.push(StackRow::Fold {
                file,
                hidden: stack_file.lines - shown,
                first: shown + 1,
                scope: None,
            });
        }
    }
    (rows, headers)
}

/// The digits the largest line number of either side of any file of `doc`
/// takes, and at least 4.
fn line_digits(doc: &DiffDocument) -> u16 {
    let largest = doc
        .files
        .iter()
        .flat_map(|file| [&file.base_text, &file.buffer_text])
        .map(|text| text.lines().count())
        .max()
        .unwrap_or(0);
    let digits = largest.checked_ilog10().map_or(1, |log| log + 1);
    u16::try_from(digits).unwrap_or(u16::MAX).max(4)
}

#[cfg(test)]
mod tests {
    use super::{
        SideText, StackEntry, StackFile, StackNote, StackRow, StackRows, StackWindow, StatusStack,
        STACK_CONTEXT, STACK_SIDE_MAX_BYTES,
    };
    use crate::{
        commit_preview::PreviewHighlights,
        display_map::syntax_theme::SyntaxStyles,
        git_status::{RowKind, SectionKind},
        test_fixture::diff_changes::{numbered, scope_text},
        theme::Theme,
        workspace::diff::BaseHighlightMemo,
    };
    use std::{
        iter,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use stoat_language::LanguageRegistry;

    /// Each entry keeps one file in entry order with the lines its diff adds
    /// and removes, and an entry whose two sides hold the same text reads its
    /// note there.
    #[test]
    fn a_stack_keeps_one_file_per_entry_in_entry_order() {
        let stack = build(vec![
            entry("a.txt", SectionKind::Staged, text("a\n"), text("b\n")),
            entry(
                "b.txt",
                SectionKind::Unstaged,
                text("same\n"),
                text("same\n"),
            ),
            entry("c.txt", SectionKind::Unstaged, text("c\n"), text("d\n")),
            entry("d.txt", SectionKind::Untracked, text(""), text("new\n")),
        ]);
        let files: Vec<(&str, Option<StackNote>, u32, u32)> = stack
            .document
            .files
            .iter()
            .zip(&stack.files)
            .map(|(file, stack_file)| {
                let StackFile {
                    note,
                    added,
                    removed,
                    ..
                } = *stack_file;
                (file.rel_path.as_str(), note, added, removed)
            })
            .collect();

        assert_eq!(
            files,
            [
                ("a.txt", None, 1, 1),
                ("b.txt", Some(StackNote::Unchanged), 0, 0),
                ("c.txt", None, 1, 1),
                ("d.txt", None, 1, 0),
            ],
        );
    }

    /// A binary side, a side too large to read, and a text past the limit
    /// each show a note under the file's header, and none of them takes a
    /// hunk. Each such side joins the document empty, and a text side beside
    /// it keeps its text.
    #[test]
    fn a_binary_or_oversized_side_reads_a_note_and_no_hunk() {
        let long = "x".repeat(STACK_SIDE_MAX_BYTES + 1);
        let stack = build(vec![
            entry("a.png", SectionKind::Staged, SideText::Binary, text("x\n")),
            entry(
                "b.txt",
                SectionKind::Unstaged,
                text("a\n"),
                SideText::TooLarge,
            ),
            entry(
                "c.txt",
                SectionKind::Unstaged,
                text("a\n"),
                SideText::Text(long),
            ),
        ]);
        let noted = |file, note| [StackRow::Header { file }, StackRow::Note { file, note }];

        let lengths: Vec<(usize, usize)> = stack
            .document
            .files
            .iter()
            .map(|file| (file.base_text.len(), file.buffer_text.len()))
            .collect();

        assert_eq!(
            (stack.rows, stack.document.chunks.len(), lengths),
            (
                [
                    noted(0, StackNote::Binary),
                    noted(1, StackNote::TooLarge),
                    noted(2, StackNote::TooLarge),
                ]
                .concat(),
                0,
                vec![(0, 2), (2, 0), (2, 0)],
            ),
        );
    }

    /// A fold counts the unchanged lines before the first hunk, between the
    /// two hunks, and after the last. A 40 line text changed at lines 10 and
    /// 30 shows lines 7 to 13 and 27 to 33 and folds the rest.
    #[test]
    fn fold_rows_count_the_lines_before_between_and_after_the_hunks() {
        let (base, new) = changed_at_10_and_30();
        let stack = build(vec![entry("a.txt", SectionKind::Unstaged, base, new)]);
        let chunks = &stack.document.files[0].chunks;
        let fold = |hidden, first| StackRow::Fold {
            file: 0,
            hidden,
            first,
            scope: None,
        };
        let hunk = |chunk| {
            (0..7).map(move |row| StackRow::Line {
                file: 0,
                chunk,
                row,
            })
        };

        assert_eq!(
            stack.rows,
            iter::once(StackRow::Header { file: 0 })
                .chain([fold(6, 1)])
                .chain(hunk(chunks[0]))
                .chain([fold(13, 14)])
                .chain(hunk(chunks[1]))
                .chain([fold(7, 34)])
                .collect::<Vec<_>>(),
        );
    }

    /// An untracked file is one hunk of every line, so it reads whole with no
    /// fold, and its file counts its lines.
    #[test]
    fn an_untracked_entry_reads_every_line_with_no_fold() {
        let stack = build(vec![untracked_three_lines()]);
        let chunk = stack.document.files[0].chunks[0];

        assert_eq!(
            (stack.rows, stack.files[0].lines),
            (
                iter::once(StackRow::Header { file: 0 })
                    .chain((0..3).map(|row| StackRow::Line {
                        file: 0,
                        chunk,
                        row
                    }))
                    .collect::<Vec<_>>(),
                3,
            ),
        );
    }

    /// The fold before a hunk carries the Scope of the hunk's first change, so
    /// a change inside a function reads the function on the fold above it.
    #[test]
    fn a_chunk_carries_the_scope_of_its_first_change() {
        let head: String = (1..=8).map(|line| format!("// {line}\n")).collect();
        let body = |fourth: &str| {
            text(&format!(
                "{head}fn alpha() {{\n    1;\n    2;\n    3;\n    {fourth};\n    5;\n}}\n"
            ))
        };
        let stack = build(vec![entry(
            "a.rs",
            SectionKind::Staged,
            body("4"),
            body("40"),
        )]);
        let scopes: Vec<String> = stack
            .rows
            .iter()
            .filter_map(|row| match row {
                StackRow::Fold {
                    scope: Some(scope), ..
                } => Some(scope_text(scope)),
                _ => None,
            })
            .collect();

        assert_eq!(scopes, ["fn alpha"]);
    }

    /// The window stops at the later of the last page's first row and the
    /// last file's header. A 40 line file with two hunks and a three line
    /// untracked file hold 22 rows, with the second header at row 18. A
    /// window off the top gives a row to the row over it, so a 2 row pane's
    /// last page starts at row 21.
    #[test]
    fn the_window_stops_at_the_last_header_or_the_last_page() {
        let stack = two_files();
        let scroll = |want, height| stack.window(want, height).scroll;

        assert_eq!(
            (
                stack.headers.clone(),
                [scroll(100, 2), scroll(100, 10), scroll(5, 10)]
            ),
            (vec![0, 18], [21, 18, 5]),
        );
    }

    /// A window counts the files whose header stands above its first row and
    /// gives a row of the pane to the row that counts them, none at the
    /// stack's top. A window that starts at the second header counts the
    /// first file, and one a row past it counts both. A one row pane keeps
    /// its row, and so does a pane that holds the whole of a one file stack,
    /// whose window stays at the top past any row it wants.
    #[test]
    fn the_window_counts_the_headers_above_its_first_row() {
        let stack = two_files();
        let one_file = build(vec![entry(
            "a.txt",
            SectionKind::Staged,
            text("a\n"),
            text("b\n"),
        )]);
        let window = |scroll, above, body_rows| StackWindow {
            scroll,
            above,
            body_rows,
        };

        assert_eq!(
            [
                stack.window(0, 10),
                stack.window(18, 10),
                stack.window(19, 4),
                stack.window(19, 1),
                one_file.window(5, 10),
            ],
            [
                window(0, 0, 10),
                window(18, 1, 9),
                window(19, 2, 3),
                window(19, 2, 1),
                window(0, 0, 10),
            ],
        );
    }

    /// A window off the stack's top shows the rows under the row over it, two
    /// fewer here as a scaled pane's can be, and a window at the top shows the
    /// whole pane's rows. Either way the scroll stops at the second header.
    #[test]
    fn a_window_off_the_top_takes_the_rows_under_the_row_over_it() {
        let stack = two_files();
        let rows = StackRows {
            whole: 16,
            under: 14,
        };
        let window = |scroll, above, body_rows| StackWindow {
            scroll,
            above,
            body_rows,
        };

        assert_eq!(
            [stack.window_over(18, rows), stack.window_over(0, rows)],
            [window(18, 1, 14), window(0, 0, 16)],
        );
    }

    /// A row belongs to the file whose header stands at or above it.
    #[test]
    fn each_row_belongs_to_the_file_whose_header_stands_above_it() {
        let stack = two_files();

        assert_eq!([0, 17, 18, 21].map(|row| stack.file_at(row)), [0, 0, 1, 1]);
    }

    /// A line number takes the digits of the largest line number of either
    /// side of any file, and at least 4.
    #[test]
    fn a_line_number_takes_the_largest_number_s_digits_or_four() {
        let long = numbered(12_345);
        let digits = |base: &str, new: &str| {
            build(vec![entry(
                "a.txt",
                SectionKind::Staged,
                text(base),
                text(new),
            )])
            .digits
        };

        assert_eq!(
            [
                digits("a\n", "b\n"),
                digits("a\n", &long),
                digits(&long, "a\n")
            ],
            [4, 5, 5],
        );
    }

    /// With syntax colors to attach, both sides of a file the stack diffs
    /// carry them.
    #[test]
    fn highlights_color_both_sides_of_a_diffed_file() {
        let highlights = PreviewHighlights {
            styles: SyntaxStyles::from_theme(&Theme::empty()),
            cache: Arc::new(Mutex::new(BaseHighlightMemo::default())),
            enabled: true,
        };
        let entries = vec![entry(
            "a.rs",
            SectionKind::Staged,
            text("fn a() {}\n"),
            text("fn a() { 1 }\n"),
        )];
        let stack = StatusStack::build(
            &LanguageRegistry::standard(),
            Path::new("/repo"),
            entries,
            STACK_CONTEXT,
            Some(&highlights),
        );
        let file = &stack.document.files[0];

        assert_eq!(
            (
                file.base_highlights.is_some(),
                file.buffer_highlights.is_some()
            ),
            (true, true),
        );
    }

    /// A page window stops where the last page fills the pane, counts no file
    /// above its first row, and gives every row of the pane to the stack's
    /// rows. A 29 line untracked file holds 30 rows, so a 10 row pane's last
    /// page starts at row 20.
    #[test]
    fn a_page_window_stops_at_the_last_page_and_counts_no_file_above() {
        let stack = build(vec![entry(
            "n.txt",
            SectionKind::Untracked,
            text(""),
            text(&numbered(29)),
        )]);
        let window = |scroll| StackWindow {
            scroll,
            above: 0,
            body_rows: 10,
        };

        assert_eq!(
            (
                stack.rows.len(),
                [0, 12, 99].map(|want| stack.page_window(want, 10))
            ),
            (30, [window(0), window(12), window(20)]),
        );
    }

    /// The stack of a 40 line file changed at lines 10 and 30 and a three line
    /// untracked file.
    fn two_files() -> StatusStack {
        let (base, new) = changed_at_10_and_30();
        build(vec![
            entry("a.txt", SectionKind::Unstaged, base, new),
            untracked_three_lines(),
        ])
    }

    /// A 40 line text and the same text with lines 10 and 30 changed.
    fn changed_at_10_and_30() -> (SideText, SideText) {
        let base = numbered(40);
        let new = base
            .replace("\n10\n", "\n10 changed\n")
            .replace("\n30\n", "\n30 changed\n");
        (text(&base), text(&new))
    }

    /// An untracked file of three lines.
    fn untracked_three_lines() -> StackEntry {
        entry(
            "new.txt",
            SectionKind::Untracked,
            text(""),
            text("a\nb\nc\n"),
        )
    }

    /// An entry of a modified file at `rel` in `section`, with `section`'s
    /// sides holding `base` and `new`.
    fn entry(rel: &str, section: SectionKind, base: SideText, new: SideText) -> StackEntry {
        StackEntry {
            rel: PathBuf::from(rel),
            section,
            kind: RowKind::Modified,
            sides: section.patch_sides(),
            base,
            new,
        }
    }

    fn text(text: &str) -> SideText {
        SideText::Text(text.to_string())
    }

    /// The stack of `entries` in a repository at `/repo`, with the standard
    /// languages and no syntax colors.
    fn build(entries: Vec<StackEntry>) -> StatusStack {
        StatusStack::build(
            &LanguageRegistry::standard(),
            Path::new("/repo"),
            entries,
            STACK_CONTEXT,
            None,
        )
    }
}
