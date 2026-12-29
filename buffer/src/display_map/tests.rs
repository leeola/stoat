use super::{
    BlockPlacement, BlockProperties, BlockRowKind, BlockStyle, ChunkRendererId, Crease, DisplayMap,
    DisplayPoint, DisplayRow, DisplaySnapshot, FoldPlaceholder, GutterNumbering, HighlightStyle,
    HighlightStyleInterner, Highlights, InlayKind, InlayPoint, PreviewPart, PreviewText,
    SemanticTokenHighlight, TabPoint, WrapPoint, WrapSync, display_width,
    highlights::HighlightEndpoints, sampler,
};
use crate::{
    buffer::{BufferId, TextBuffer, TextBufferSnapshot},
    diff_map::{DiffHunk, DiffHunkStatus, DiffMap},
    multi_buffer::{MultiBuffer, ShownRange},
};
use std::{
    any::TypeId,
    ops::Range,
    pin::pin,
    sync::{Arc, RwLock},
};
use stoat_language::structural_diff;
use stoat_scheduler::{Executor, TestScheduler};
use stoat_text::Point;

fn test_executor() -> Executor {
    Executor::new(Arc::new(TestScheduler::new()))
}

fn create_display_map(content: &str) -> DisplayMap {
    let buffer = TextBuffer::with_text(BufferId::new(0), content);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    DisplayMap::new(multi_buffer, test_executor(), crate::test_notify())
}

fn one_token(
    display_map: &DisplayMap,
) -> (Arc<[SemanticTokenHighlight]>, Arc<HighlightStyleInterner>) {
    let snap = display_map.multi_buffer.snapshot();
    let mut interner = HighlightStyleInterner::default();
    let style = interner.push(HighlightStyle::default());
    let tokens: Arc<[SemanticTokenHighlight]> = [SemanticTokenHighlight {
        range: snap.anchor_at(0, stoat_text::Bias::Right)
            ..snap.anchor_at(3, stoat_text::Bias::Left),
        style,
    }]
    .into_iter()
    .collect();
    (tokens, Arc::new(interner))
}

fn assert_moved_once(display_map: &DisplayMap, seen: &mut u64, what: &str) {
    assert_eq!(
        display_map.settings_generation,
        *seen + 1,
        "{what} moves the generation one step",
    );
    *seen = display_map.settings_generation;
}

/// Every setter that changes what a pane paints moves the generation, one
/// step per call.
///
/// No layer version sees any of these. A masked editor and an unmasked one
/// carry the same fold, inlay, wrap, and block versions, so a paint key
/// built from those alone would call them the same frame.
#[test]
fn every_setter_moves_the_settings_generation() {
    let mut dm = create_display_map("alpha\nbeta\ngamma\n");
    let (tokens, interner) = one_token(&dm);
    let buffer_id = BufferId::new(0);
    let mut seen = dm.settings_generation;

    dm.set_show_deleted_blocks(true);
    assert_moved_once(&dm, &mut seen, "set_show_deleted_blocks");

    dm.set_masked(true);
    assert_moved_once(&dm, &mut seen, "set_masked");

    dm.set_syntax_highlighting(false);
    assert_moved_once(&dm, &mut seen, "set_syntax_highlighting");

    dm.set_clip_at_line_ends(true);
    assert_moved_once(&dm, &mut seen, "set_clip_at_line_ends");

    dm.set_diagnostics_max_severity(Some(super::DiagnosticSeverity::Warning));
    assert_moved_once(&dm, &mut seen, "set_diagnostics_max_severity");

    dm.set_wrap_width(Some(20));
    assert_moved_once(&dm, &mut seen, "set_wrap_width");

    dm.set_gutter_numbering(GutterNumbering::LineColumn);
    assert_moved_once(&dm, &mut seen, "set_gutter_numbering");

    dm.set_conflict_padding_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(0),
        vec!["pad".to_string()],
        BlockStyle::Fixed,
    )]);
    assert_moved_once(&dm, &mut seen, "set_conflict_padding_blocks");

    dm.set_semantic_token_highlights(buffer_id, tokens.clone(), interner.clone());
    assert_moved_once(&dm, &mut seen, "set_semantic_token_highlights");

    let channel =
        super::highlights::BufferSemanticTokens::new(tokens.clone(), interner.clone(), |_| 0);
    dm.set_semantic_token_channel(buffer_id, channel, true);
    assert_moved_once(&dm, &mut seen, "set_semantic_token_channel");

    dm.set_lsp_token_channel(
        buffer_id,
        dm.batched_token_channel(tokens, interner.clone()),
    );
    assert_moved_once(&dm, &mut seen, "set_lsp_token_channel");

    dm.swap_style_interner(&interner);
    assert_moved_once(&dm, &mut seen, "swap_style_interner");

    dm.invalidate_semantic_highlights(buffer_id);
    assert_moved_once(&dm, &mut seen, "invalidate_semantic_highlights");

    let snap = dm.multi_buffer.snapshot();
    let range =
        snap.anchor_at(0, stoat_text::Bias::Right)..snap.anchor_at(5, stoat_text::Bias::Left);

    let key = super::highlights::HighlightKey::layer(
        super::highlights::HighlightLayer::DocumentHighlightRead,
    );
    dm.highlight_text(key, vec![range.clone()], HighlightStyle::default());
    assert_moved_once(&dm, &mut seen, "highlight_text");

    assert!(dm.clear_highlights(key), "the key was just installed");
    assert_moved_once(&dm, &mut seen, "clear_highlights");

    let ids = dm.insert_creases([Crease::inline(range.clone(), FoldPlaceholder::default())]);
    assert_moved_once(&dm, &mut seen, "insert_creases");

    dm.remove_creases(ids);
    assert_moved_once(&dm, &mut seen, "remove_creases");

    dm.set_lsp_folding_ranges(buffer_id, vec![(range, None)]);
    assert_moved_once(&dm, &mut seen, "set_lsp_folding_ranges");

    dm.set_shown_ranges(
        vec![ShownRange {
            range: 0..5,
            label_above: None,
        }],
        None,
    );
    assert_moved_once(&dm, &mut seen, "set_shown_ranges");

    dm.clear_shown_ranges();
    assert_moved_once(&dm, &mut seen, "clear_shown_ranges");
}

/// A setter handed the value it already holds moves nothing.
///
/// Some of these are documented as safe to call every frame, so a
/// generation that moved on every call would defeat the cache it exists to
/// serve. Only the setters whose value compares cheaply can promise this.
#[test]
fn a_setter_handed_what_it_holds_moves_nothing() {
    let mut dm = create_display_map("alpha\nbeta\ngamma\n");
    dm.set_masked(true);
    dm.set_syntax_highlighting(false);
    dm.set_clip_at_line_ends(true);
    dm.set_diagnostics_max_severity(Some(super::DiagnosticSeverity::Warning));
    dm.set_wrap_width(Some(20));
    dm.set_show_deleted_blocks(true);
    dm.set_gutter_numbering(GutterNumbering::LineColumn);
    dm.clear_shown_ranges();
    let settled = dm.settings_generation;

    dm.set_masked(true);
    dm.set_syntax_highlighting(false);
    dm.set_clip_at_line_ends(true);
    dm.set_diagnostics_max_severity(Some(super::DiagnosticSeverity::Warning));
    dm.set_wrap_width(Some(20));
    dm.set_show_deleted_blocks(true);
    dm.set_gutter_numbering(GutterNumbering::LineColumn);
    dm.clear_shown_ranges();

    assert_eq!(
        dm.settings_generation, settled,
        "a second round of the same values changed nothing",
    );
}

/// A crease call that adds and drops nothing moves nothing, so a caller
/// dropping creases already gone costs no repaint.
#[test]
fn a_crease_call_that_changes_no_crease_moves_nothing() {
    let mut dm = create_display_map("alpha\nbeta\ngamma\n");
    let range = {
        let snap = dm.multi_buffer.snapshot();
        snap.anchor_at(0, stoat_text::Bias::Right)..snap.anchor_at(5, stoat_text::Bias::Left)
    };
    let ids = dm.insert_creases([Crease::inline(range, FoldPlaceholder::default())]);
    dm.remove_creases(ids.clone());
    let settled = dm.settings_generation;

    dm.remove_creases(ids);
    dm.insert_creases([]);

    assert_eq!(dm.settings_generation, settled);
}

/// A token install its caller marks as restyling nothing moves no
/// generation, so a pane replays and an endpoint cache stays built across a
/// parse that landed the tokens already on screen.
#[test]
fn an_install_that_restyles_nothing_moves_no_paint_version() {
    let mut dm = create_display_map("alpha\nbeta\ngamma\n");
    let (tokens, interner) = one_token(&dm);
    let buffer_id = BufferId::new(0);
    dm.set_semantic_token_highlights(buffer_id, tokens.clone(), interner.clone());
    let before = dm.snapshot().paint_version();

    let channel = super::highlights::BufferSemanticTokens::new(tokens, interner, |_| 0);
    dm.set_semantic_token_channel(buffer_id, channel, false);

    assert_eq!(dm.snapshot().paint_version(), before);
}

/// Two snapshots with nothing between them share a paint version.
///
/// This is what a pane cache reads to skip a repaint, so it has to hold
/// across a frame where the editor did nothing to the display.
///
/// Turning syntax coloring off is the change that follows, because it
/// reaches the snapshot down the highlight-refresh path rather than through
/// a rebuild, which is the other place the generation is stamped.
#[test]
fn two_snapshots_over_an_unchanged_map_share_a_paint_version() {
    let mut dm = create_display_map("alpha\nbeta\ngamma\n");
    let first = dm.snapshot().paint_version();
    let second = dm.snapshot().paint_version();

    assert_eq!(second, first, "nothing changed between the two snapshots");

    dm.set_syntax_highlighting(false);
    let after = dm.snapshot().paint_version();
    assert_ne!(after, first, "and turning syntax coloring off changed it");
}

fn create_display_map_with_diff(content: &str, diff_map: DiffMap) -> DisplayMap {
    let mut buffer = TextBuffer::with_text(BufferId::new(0), content);
    buffer.diff_map = Some(diff_map);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.set_show_deleted_blocks(true);
    display_map
}

fn make_diff_with_deletion(
    after_line: u32,
    base_text: &str,
    byte_range: Range<usize>,
    _line_count: u32,
) -> DiffMap {
    let mut dm = DiffMap::default();
    dm.set_base_text(Arc::new(base_text.to_string()));
    dm.push_hunk(DiffHunk {
        status: DiffHunkStatus::Deleted,
        unstaged_lines: std::iter::once((after_line + 1)..(after_line + 1)).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: after_line + 1,
        buffer_line_range: (after_line + 1)..(after_line + 1),
        base_byte_range: byte_range,
        anchor_range: None,
        token_detail: None,
    });
    dm
}

/// Recomputing a diff stamps a fresh version whether or not anything moved,
/// and every version bump used to drop and re-add every deleted-line block.
/// A keystroke that leaves the hunks alone should leave the blocks alone,
/// which the ids show directly since each insert mints a new one.
#[test]
fn a_diff_refresh_that_changes_no_hunk_keeps_the_same_blocks() {
    let base = "line1\ndeleted\nline2";
    let mut buffer = TextBuffer::with_text(BufferId::new(0), "line1\nline2");
    buffer.diff_map = Some(make_diff_with_deletion(0, base, 6..13, 1));
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.set_show_deleted_blocks(true);

    display_map.snapshot();
    let first = display_map.inserted_diff_block_ids.clone();
    assert_eq!(first.len(), 1, "the deleted hunk contributes one block");

    // A re-diff after an edit elsewhere finds the same hunks and puts them
    // in a map carrying a new version.
    shared.write().expect("poisoned").diff_map = Some(make_diff_with_deletion(0, base, 6..13, 1));
    display_map.snapshot();

    assert_eq!(
        display_map.inserted_diff_block_ids, first,
        "a refresh finding the same hunks re-splices nothing",
    );
}

/// A refresh that found one new hunk should cost one block, not a whole new
/// set. The ids show it: an untouched hunk keeps the block it already had.
#[test]
fn a_refresh_finding_a_new_hunk_keeps_the_other_blocks() {
    let base = "line1\ndeleted\nline2\ngone\nline3";
    let mut buffer = TextBuffer::with_text(BufferId::new(0), "line1\nline2\nline3");
    buffer.diff_map = Some(make_diff_with_deletion(0, base, 6..13, 1));
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.set_show_deleted_blocks(true);

    display_map.snapshot();
    let first = display_map.inserted_diff_block_ids.clone();
    assert_eq!(first.len(), 1);

    // The same hunk plus one further down the file.
    let mut grown = make_diff_with_deletion(0, base, 6..13, 1);
    grown.push_hunk(DiffHunk {
        status: DiffHunkStatus::Deleted,
        unstaged_lines: std::iter::once(2..2).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: 2,
        buffer_line_range: 2..2,
        base_byte_range: 19..24,
        anchor_range: None,
        token_detail: None,
    });
    shared.write().expect("poisoned").diff_map = Some(grown);
    display_map.snapshot();

    let after = display_map.inserted_diff_block_ids.clone();
    assert_eq!(after.len(), 2, "the new hunk adds a block");
    assert_eq!(
        after[0], first[0],
        "the hunk that did not move keeps the block it had",
    );
}

/// A line removed ahead of the first one shows above each row that line wraps
/// onto, and it stays the top row while text goes in front of that line.
#[test]
fn a_line_removed_at_the_top_shows_above_the_first_row() {
    let base = "gone\nalpha beta\ntwo";
    let text = "alpha beta\ntwo";
    let mut buffer = TextBuffer::with_text(BufferId::new(0), text);
    buffer.diff_map = Some(DiffMap::from_structural_changes(
        structural_diff::diff(base, text),
        Arc::new(base.to_string()),
        text,
    ));
    let shared = Arc::new(RwLock::new(buffer));
    let mut map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    map.set_show_deleted_blocks(true);
    map.set_wrap_width(Some(8));
    let loaded = block_rows(&mut map);

    shared.write().expect("poisoned").edit(0..0, "new\n");
    assert_eq!(
        (loaded, block_rows(&mut map)),
        (
            ["gone", "buf0", "buf0", "buf1"].map(String::from).to_vec(),
            ["gone", "buf0", "buf1", "buf1", "buf2"]
                .map(String::from)
                .to_vec(),
        ),
    );
}

/// Diff the text of `diffed` against `base`, and land the answer on `buffer`.
fn land_diff(buffer: &RwLock<TextBuffer>, base: &str, diffed: &TextBufferSnapshot) {
    let text = diffed.visible_text.to_string();
    let mut diff_map = DiffMap::from_structural_changes(
        structural_diff::diff(base, &text),
        Arc::new(base.to_string()),
        &text,
    );
    diff_map.anchor_hunks(diffed);
    buffer.write().expect("poisoned").diff_map = Some(diff_map);
}

/// A map over `buffer` that shows the removed lines of its diff in one column.
fn removed_lines_view(buffer: &Arc<RwLock<TextBuffer>>) -> DisplayMap {
    let mut map = DisplayMap::new(
        MultiBuffer::singleton(buffer.clone()),
        test_executor(),
        crate::test_notify(),
    );
    map.set_show_deleted_blocks(true);
    map
}

/// A buffer of `text` diffed against `base`, and its [`removed_lines_view`].
fn diffed_view(base: &str, text: &str) -> (Arc<RwLock<TextBuffer>>, DisplayMap) {
    let buffer = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text)));
    let diffed = buffer.read().expect("poisoned").snapshot.clone();
    land_diff(&buffer, base, &diffed);
    let map = removed_lines_view(&buffer);
    (buffer, map)
}

/// The text of each display row, with a `-` ahead of each removed line.
fn stacked_text(map: &mut DisplayMap) -> String {
    let snapshot = map.snapshot();
    (0..snapshot.line_count())
        .map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { .. } => snapshot.display_line(row),
            BlockRowKind::Block { block, line_index } => format!("-{}", block.get_line(line_index)),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A byte range of a text and what takes its place.
type TextEdit<'a> = (Range<usize>, &'a str);

/// Lines open and go beside the removed ones before the next diff lands, which
/// leaves each removed line below the last line that is above it in the base.
///
/// Replaced lines pair in order with the ones they replaced, so a line that goes
/// from among them moves each removed line below it.
#[test]
fn a_removed_line_keeps_its_place_while_its_diff_is_older_than_the_text() {
    let after = |edits: &[TextEdit<'_>]| {
        let base = "a\n1\nb\nc\n2\nd\ne\n3\nf";
        let (buffer, mut map) = diffed_view(base, "a\nb\nc\nd\ne\nf");
        let settled = stacked_text(&mut map);

        let mut rows = String::new();
        for (range, typed) in edits {
            let mut buffer = buffer.write().expect("poisoned");
            buffer.edit(range.clone(), typed);
            drop(buffer);
            rows = stacked_text(&mut map);
        }
        map.set_wrap_width(Some(40));
        assert_eq!(
            [&mut map, &mut removed_lines_view(&buffer)].map(stacked_text),
            [rows.clone(), rows.clone()],
            "a new width and a view that opens should show the same rows",
        );

        for _ in edits {
            buffer.write().expect("poisoned").undo();
        }
        assert_eq!(
            stacked_text(&mut map),
            settled,
            "an undo should bring each row back",
        );
        rows
    };

    let retyped = (0..11, "t\nu\nv\nw\nx\ny");
    assert_eq!(
        [
            after(&[(0..0, "n\n")]),
            after(&[(2..2, "n\n")]),
            after(&[(0..2, "")]),
            after(&[(2..6, "")]),
            after(&[(0..6, "")]),
            after(&[retyped.clone(), (0..0, "n\n")]),
            after(&[retyped, (0..2, "")]),
        ],
        [
            "n a -1 b c -2 d e -3 f",
            "a -1 n b c -2 d e -3 f",
            "-1 b c -2 d e -3 f",
            "a -1 -2 d e -3 f",
            "-1 -2 d e -3 f",
            "n -1 t u -2 v w -3 x y",
            "u -1 v w -2 x y -3",
        ],
    );
}

/// The text moves on while a diff runs. A view that does not paint meanwhile
/// takes the edits and the landing in one sync.
#[test]
fn a_diff_that_lands_on_a_later_text_shows_its_removed_lines_in_place() {
    let landed =
        |[base, text]: [&str; 2], first: TextEdit<'_>, base_then: &str, later: TextEdit<'_>| {
            [true, false].map(|paints| {
                let (buffer, mut map) = diffed_view(base, text);
                map.snapshot();

                let edit = |(range, typed): &TextEdit<'_>| {
                    let mut buffer = buffer.write().expect("poisoned");
                    buffer.edit(range.clone(), typed);
                    buffer.snapshot.clone()
                };
                let diffed = edit(&first);
                edit(&later);
                if paints {
                    map.snapshot();
                }
                land_diff(&buffer, base_then, &diffed);
                stacked_text(&mut map)
            })
        };

    let base = "a\n1\nb\nc\n2\nd\ne\n3\nf";
    let far_down = "x\ny\nz\na\n1\nb\nc\n2\nd\ne\n3\nf";
    assert_eq!(
        [
            landed(
                [base, "a\nb\nc\n2\nd\ne\n3\nf"],
                (6..8, ""),
                base,
                (0..0, "x\ny\nz\n"),
            ),
            landed(
                [base, "a\n1\nb\nc\nd\ne\nf"],
                (0..4, "n\na\n"),
                base,
                (4..8, ""),
            ),
            landed(
                ["m\nm\n1\nm\nm", "m\nm\nm\nm"],
                (0..2, ""),
                "m\nm\n1\nm",
                (5..5, "!"),
            ),
            landed(
                [far_down, "x\ny\nz\na\nb\nc\nd\ne\nf"],
                (0..6, ""),
                "a\nb\nc\nd\ne\nf",
                (11..11, "!"),
            ),
        ],
        [
            ["x y z a -1 b c -2 d e 3 f"; 2],
            ["n a -1 -2 d e -3 f"; 2],
            ["m m -1 m!"; 2],
            ["a b c d e f!"; 2],
        ],
    );
}

/// A commit can put other lines at the bytes that the removed ones had, as many
/// of them or not.
#[test]
fn a_new_base_shows_its_own_removed_lines_at_the_same_bytes() {
    let (buffer, mut map) = diffed_view("aa\nbb\nend", "x\nend");
    let diffed = buffer.read().expect("poisoned").snapshot.clone();
    let mut shown = vec![stacked_text(&mut map)];
    for base in ["cc\ndd\nend", "ccccc\nend"] {
        land_diff(&buffer, base, &diffed);
        shown.push(stacked_text(&mut map));
    }
    assert_eq!(shown, ["-aa -bb x end", "-cc -dd x end", "-ccccc x end"]);
}

/// A buffer whose text from row 3 on is `from_row_3`, then "five", with row 3
/// paired as a Modified hunk against the base line "alpha beta gamma", and
/// deleted blocks shown at wrap width 12.
///
/// At that width the base line breaks into "alpha beta " and "gamma", which
/// shows behind the 4-cell continuation indent. So the second segment
/// overflows below a live line that takes one row, and sits beside the second
/// row of one that takes two.
fn paired_view(from_row_3: &str) -> (Arc<RwLock<TextBuffer>>, DisplayMap) {
    let base = "alpha beta gamma\n";
    let text = format!("one\ntwo\nthree\n{from_row_3}\nfive\n");
    let mut buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let mut diff_map = DiffMap::from_hunks(
        [DiffHunk {
            status: DiffHunkStatus::Modified,
            unstaged_lines: std::iter::once(3..4).collect(),
            marked_rows: Vec::new(),
            relocated_rows: Vec::new(),
            buffer_start_line: 3,
            buffer_line_range: 3..4,
            base_byte_range: 0..base.len(),
            anchor_range: None,
            token_detail: None,
        }],
        Some(Arc::new(base.to_string())),
    );
    diff_map.set_text(&buffer.snapshot);
    buffer.diff_map = Some(diff_map);
    let shared = Arc::new(RwLock::new(buffer));
    let mut map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    map.set_show_deleted_blocks(true);
    map.set_pair_modified_hunks(true);
    map.set_wrap_width(Some(12));
    (shared, map)
}

/// A typed character that wraps a paired live line onto a second row gives its
/// base line a row beside that one, so the overflow block below it goes.
#[test]
fn typing_a_paired_line_onto_a_second_row_moves_its_overflow() {
    let (shared, mut map) = paired_view("alpha beta x");
    assert_eq!(
        block_rows(&mut map),
        ["buf0", "buf1", "buf2", "buf3", "    gamma", "buf4", "buf5"],
        "the live line takes one row, so the base line's second segment overflows below it",
    );

    let end = "one\ntwo\nthree\nalpha beta x".len();
    shared.write().expect("poisoned").edit(end..end, "y");

    assert_eq!(
        block_rows(&mut map),
        ["buf0", "buf1", "buf2", "buf3", "buf3", "buf4", "buf5"],
        "the live line wraps onto a second row, which holds the base line's second segment",
    );
}

/// A typed character that wraps nothing moves no row count, so every diff block
/// keeps its id and the overflow stays below its line.
#[test]
fn typing_inside_a_paired_line_keeps_its_blocks() {
    let (shared, mut map) = paired_view("alpha beta");
    let rows = block_rows(&mut map);
    let ids = map.inserted_diff_block_ids.clone();

    let start = "one\ntwo\nthree\n".len();
    shared.write().expect("poisoned").edit(start..start, "y");

    assert_eq!(
        (block_rows(&mut map), map.inserted_diff_block_ids.clone()),
        (rows, ids),
        "the rows and the block ids stand as they were",
    );
}

/// Two columns and one can wrap at the same width, and then the layout alone
/// says which base lines take rows of their own.
#[test]
fn a_change_of_layout_moves_the_base_lines_of_a_replaced_line() {
    let (_shared, mut map) = paired_view("alpha beta x");
    let rows = [true, false, true].map(|pair| {
        map.set_pair_modified_hunks(pair);
        block_rows(&mut map).join(",")
    });
    assert_eq!(
        rows,
        [
            "buf0,buf1,buf2,buf3,    gamma,buf4,buf5",
            "buf0,buf1,buf2,alpha beta ,    gamma,buf3,buf4,buf5",
            "buf0,buf1,buf2,buf3,    gamma,buf4,buf5",
        ],
    );
}

/// In two columns a base line shows beside its live line, so it goes with that
/// line, overflow and all. One column blocks the whole base line, which stays.
#[test]
fn a_removed_paired_line_takes_its_overflow_along() {
    let rows = |pair: bool| {
        let (shared, mut map) = paired_view("alpha");
        map.set_pair_modified_hunks(pair);
        let before = block_rows(&mut map);

        let start = "one\ntwo\nthree\n".len();
        let end = start + "alpha\n".len();
        shared.write().expect("poisoned").edit(start..end, "");
        [before, block_rows(&mut map)].map(|rows| rows.join(","))
    };

    assert_eq!(
        [rows(true), rows(false)],
        [
            [
                "buf0,buf1,buf2,buf3,    gamma,buf4,buf5",
                "buf0,buf1,buf2,buf3,buf4",
            ],
            [
                "buf0,buf1,buf2,alpha beta ,    gamma,buf3,buf4,buf5",
                "buf0,buf1,buf2,alpha beta ,    gamma,buf3,buf4",
            ],
        ],
    );
}

/// One edit that rewrites two rows keeps their wrap rows' total while the
/// paired line among them gains a row, so the multi-row buffer edit is what
/// makes the blocks check again.
#[test]
fn rewriting_a_paired_line_and_its_neighbor_moves_its_overflow() {
    let rows = "alpha beta x\naaaa bbbb cccc";
    let (shared, mut map) = paired_view(rows);
    assert_eq!(
        block_rows(&mut map),
        [
            "buf0",
            "buf1",
            "buf2",
            "buf3",
            "    gamma",
            "buf4",
            "buf4",
            "buf5",
            "buf6"
        ],
        "the live line takes one row and its neighbor two",
    );

    let start = "one\ntwo\nthree\n".len();
    shared
        .write()
        .expect("poisoned")
        .edit(start..start + rows.len(), "alpha beta xy\naaaa");

    assert_eq!(
        block_rows(&mut map),
        [
            "buf0", "buf1", "buf2", "buf3", "buf3", "buf4", "buf5", "buf6"
        ],
        "the live line takes two rows and its neighbor one, so nothing overflows",
    );
}

/// Lines typed since the diff pair in order with the ones they replaced. So a
/// line typed anew can leave its base line to one opened above it, and no row of
/// the view moves with that.
#[test]
fn retyping_a_paired_line_below_an_opened_one_moves_its_overflow() {
    let (shared, mut map) = paired_view("alpha beta xy");
    let start = "one\ntwo\nthree\n".len();
    let opened = start + "new\n".len();
    let rows = [
        (start..start, "new\n"),
        (opened..opened + "alpha beta xy".len(), "delta zeta xy"),
    ]
    .map(|(range, typed)| {
        shared.write().expect("poisoned").edit(range, typed);
        block_rows(&mut map).join(",")
    });
    assert_eq!(
        rows,
        [
            "buf0,buf1,buf2,buf3,buf4,buf4,buf5,buf6",
            "buf0,buf1,buf2,buf3,    gamma,buf4,buf4,buf5,buf6",
        ],
    );
}

/// The tab layer takes the row above a line with a tab in it together with that
/// line, so edits around one reach the wrap rows as a single edit. What one line
/// gains there can be what the other loses.
#[test]
fn edits_on_both_sides_of_a_tab_line_move_the_overflow() {
    let (shared, mut map) = paired_view("alpha beta x\n\tmid\naaaa bbbb cccc");
    let before = block_rows(&mut map).join(",");

    let end = "one\ntwo\nthree\nalpha beta x".len();
    let tail = end + "\n\tmid\naaaa bbbb".len();
    {
        let mut buffer = shared.write().expect("poisoned");
        buffer.edit(tail..tail + " cccc".len(), "");
        buffer.edit(end..end, "y");
    }
    assert_eq!(
        [before, block_rows(&mut map).join(",")],
        [
            "buf0,buf1,buf2,buf3,    gamma,buf4,buf5,buf5,buf6,buf7",
            "buf0,buf1,buf2,buf3,buf3,buf4,buf5,buf6,buf7",
        ],
    );
}

/// An inlay hint that wraps a paired live line onto a second row moves no
/// buffer row, and the blocks still check again.
#[test]
fn an_inlay_wrapping_a_paired_line_moves_its_overflow() {
    let (_shared, mut map) = paired_view("alpha beta");
    assert_eq!(
        block_rows(&mut map),
        ["buf0", "buf1", "buf2", "buf3", "    gamma", "buf4", "buf5"],
        "the live line takes one row before the hint",
    );

    let hint_at = {
        let snapshot = map.multi_buffer.snapshot();
        snapshot.anchor_at(
            snapshot.rope().point_to_offset(Point::new(3, 10)),
            stoat_text::Bias::Right,
        )
    };
    map.splice_inlays(
        Vec::new(),
        vec![(hint_at, ": u32".to_string(), InlayKind::Hint)],
    );

    assert_eq!(
        block_rows(&mut map),
        ["buf0", "buf1", "buf2", "buf3", "buf3", "buf4", "buf5"],
        "the hint wraps the live line onto a second row, which holds the base line's second \
         segment",
    );
}

/// The lines that a fold hides stand on the wrap row that its placeholder is on.
/// They take no row from the line the fold starts on, so each segment of that
/// line's base line keeps a row beside it.
#[test]
fn a_fold_at_the_end_of_a_wrapped_paired_line_leaves_nothing_to_overflow() {
    let rows = |hidden: &str, end: Point| {
        let (_shared, mut map) = paired_view(&format!("alpha beta xy\n{hidden}"));
        map.fold(vec![Point::new(3, 13)..end]);
        block_rows(&mut map).join(",")
    };
    assert_eq!(
        [
            rows("more", Point::new(4, 4)),
            rows("more\nand more", Point::new(5, 8)),
            rows("} tail", Point::new(4, 0)),
        ],
        [
            "buf0,buf1,buf2,buf3,buf3,buf5,buf6",
            "buf0,buf1,buf2,buf3,buf3,buf6,buf7",
            "buf0,buf1,buf2,buf3,buf3,buf3,buf5,buf6",
        ],
    );
}

/// A fold hides a row and wraps the line it starts on onto another one, so the
/// rows of the view add up as before.
#[test]
fn a_fold_over_a_paired_line_beside_an_edit_takes_its_overflow_along() {
    let (shared, mut map) = paired_view("alpha beta");
    let before = block_rows(&mut map).join(",");

    let end = "one\ntwo\nthree".len();
    shared.write().expect("poisoned").edit(end..end, " more");
    map.fold(vec![Point::new(2, 10)..Point::new(3, 10)]);
    assert_eq!(
        [before, block_rows(&mut map).join(",")],
        [
            "buf0,buf1,buf2,buf3,    gamma,buf4,buf5",
            "buf0,buf1,buf2,buf2,buf4,buf5",
        ],
    );
}

#[test]
fn display_snapshot_version() {
    let mut dm = create_display_map("hello");
    let v1 = dm.snapshot().version();
    let v2 = dm.snapshot().version();
    assert_eq!(v1, v2);
}

/// A server re-answers the folding request on every settled edit, and for
/// a file whose structure nobody changed it answers the same ranges.
/// Installing that answer mints a fresh id for every crease and bumps
/// `settings_generation`, which invalidates every highlight endpoint cache,
/// so the answer has to be recognized before any of it runs.
#[test]
fn an_unchanged_folding_answer_installs_nothing() {
    let buffer = TextBuffer::with_text(BufferId::new(0), "line0\nline1\nline2\n");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut dm = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let ranges = {
        let snap = dm.multi_buffer.snapshot();
        vec![(
            snap.anchor_at(0, stoat_text::Bias::Right)..snap.anchor_at(5, stoat_text::Bias::Left),
            None,
        )]
    };
    dm.set_lsp_folding_ranges(BufferId::new(0), ranges.clone());
    dm.snapshot();

    let installed = |dm: &DisplayMap| {
        (
            dm.lsp_folding_crease_ids.get(&BufferId::new(0)).cloned(),
            dm.settings_generation,
        )
    };
    let before = installed(&dm);
    dm.set_lsp_folding_ranges(BufferId::new(0), ranges);

    assert_eq!(
        installed(&dm),
        before,
        "the same ranges are already installed",
    );

    // A different answer still installs, which is what says the compare
    // measures something.
    let moved = {
        let snap = dm.multi_buffer.snapshot();
        vec![(
            snap.anchor_at(6, stoat_text::Bias::Right)..snap.anchor_at(11, stoat_text::Bias::Left),
            None,
        )]
    };
    dm.set_lsp_folding_ranges(BufferId::new(0), moved);

    assert_ne!(installed(&dm), before, "and a real change reaches the map",);
}

#[test]
fn passthrough_coordinates() {
    let mut display_map = create_display_map("hello\nworld\n");
    let snapshot = display_map.snapshot();

    let buffer_point = Point::new(1, 3);
    let display_point = snapshot.buffer_to_display(buffer_point);
    assert_eq!(display_point, DisplayPoint::new(1, 3));

    let back = snapshot.display_to_buffer(display_point);
    assert_eq!(back, Some(buffer_point));
}

#[test]
fn line_count() {
    let mut display_map = create_display_map("line1\nline2\nline3");
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.line_count(), 3);
}

#[test]
fn line_count_survives_successive_mid_buffer_inserts() {
    let buffer = TextBuffer::with_text(BufferId::new(0), "aaaa\nbbbb\ncccc\ndddd\n");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let before = display_map.snapshot().line_count();
    assert_eq!(
        before, 5,
        "five display rows including the trailing phantom row"
    );

    for ch in ["x", "y"] {
        {
            let mut buf = shared.write().unwrap();
            buf.edit(6..6, ch);
        }
        assert_eq!(
            display_map.snapshot().line_count(),
            before,
            "a mid-buffer insert must not drop a display row",
        );
    }
}

/// The review and conflict paints resolve endpoints once per frame and
/// chunk each row against them, so what a repaint costs turns on whether
/// that resolve is reused. A hit hands back the same allocation, which is
/// the only way to see the difference from outside.
#[test]
fn a_repaint_that_changed_nothing_reuses_its_endpoints() {
    let buffer = TextBuffer::with_text(BufferId::new(0), "let x = 1\nlet y = 2\n");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let mut cache = None;
    let first = display_map
        .snapshot()
        .highlighted_endpoints_cached(0..2, &mut cache);
    let second = display_map
        .snapshot()
        .highlighted_endpoints_cached(0..2, &mut cache);
    assert!(
        Arc::ptr_eq(&first, &second),
        "an unchanged frame reuses the resolve",
    );

    // The set covers every byte of the narrower rows, so it answers for them.
    let narrower = display_map
        .snapshot()
        .highlighted_endpoints_cached(0..1, &mut cache);
    assert!(
        Arc::ptr_eq(&first, &narrower),
        "a range inside the set reuses it",
    );

    shared.write().expect("poisoned").edit(0..0, "// edit\n");
    let after_edit = display_map
        .snapshot()
        .highlighted_endpoints_cached(0..1, &mut cache);
    assert!(
        !Arc::ptr_eq(&narrower, &after_edit),
        "a buffer edit rebuilds",
    );
}

/// Blocks at rows `5..5 + count`, replacing whatever the last call left.
fn padding_blocks(map: &mut DisplayMap, count: u32) {
    map.set_conflict_padding_blocks(
        (0..count)
            .map(|i| {
                BlockProperties::from_text(
                    BlockPlacement::Below(5 + i),
                    vec![format!("pad{i}")],
                    BlockStyle::Fixed,
                )
            })
            .collect(),
    );
}

/// The carry runs once per sync over a set that does not change size from one
/// keystroke to the next, so it holds its working room rather than asking for
/// it again each time.
///
/// Shrinking the block set is what makes the reuse visible. Room sized for
/// the wide set outliving the narrow one can only have come from the wide
/// call, since a buffer built per call is sized to its own call.
#[test]
fn a_sync_reuses_the_room_the_previous_sync_asked_for() {
    let text: String = (0..60).map(|i| format!("line{i}\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );

    padding_blocks(&mut display_map, 40);
    display_map.snapshot();

    shared.write().expect("poisoned").edit(0..0, "a\n");
    display_map.snapshot();

    let carry_room = display_map.block_map.carry_row_capacity();
    assert!(
        carry_room >= 80,
        "40 blocks carry a start and an end each, so the carry read 80 rows, not {carry_room}",
    );

    padding_blocks(&mut display_map, 2);
    shared.write().expect("poisoned").edit(0..0, "b\n");
    display_map.snapshot();

    assert_eq!(
        display_map.block_map.carry_row_capacity(),
        carry_room,
        "a carry over 2 blocks keeps the room the 40-block carry took",
    );
}

/// An edit after a reload draws, whether or not a snapshot was taken of the reloaded
/// text before the edit.
#[test]
fn an_edit_after_a_reset_draws() {
    let drawn = [false, true].map(|between| {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            "one\ntwo\n",
        )));
        let mut map = DisplayMap::new(
            MultiBuffer::singleton(shared.clone()),
            test_executor(),
            crate::test_notify(),
        );
        map.snapshot();

        shared.write().expect("poisoned").reset("three\nfour");
        if between {
            map.snapshot();
        }
        shared.write().expect("poisoned").edit(5..5, "\nmore");
        chunk_text(&mut map)
    });
    assert_eq!(drawn, ["three\nmore\nfour", "three\nmore\nfour"]);
}

#[test]
fn insert_blocks_after_snapshot_grows_line_count() {
    let mut display_map = create_display_map("line1\nline2\nline3");
    // Prime the snapshot cache, then insert a one-row block. The next
    // snapshot must rebuild and reflect the added row rather than return
    // the cached snapshot taken before the insert.
    assert_eq!(display_map.snapshot().line_count(), 3);

    display_map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(0),
        vec!["extra".to_string()],
        BlockStyle::Fixed,
    )]);

    assert_eq!(display_map.snapshot().line_count(), 4);
}

#[test]
fn a_block_below_the_last_row_shows_once_through_an_insert_and_an_edit() {
    let block_rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| matches!(snapshot.classify_row(row), BlockRowKind::Block { .. }))
            .collect::<Vec<_>>()
    };

    for (content, last_row, rows) in [
        ("line1", 0, vec![false, true]),
        ("line1\nline2", 1, vec![false, false, true]),
    ] {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            content,
        )));
        let multi_buffer = MultiBuffer::singleton(shared.clone());
        let mut map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
        map.snapshot();
        map.insert_blocks(vec![BlockProperties::from_text(
            BlockPlacement::Below(last_row),
            vec!["extra".to_string()],
            BlockStyle::Fixed,
        )]);
        let inserted = block_rows(&mut map);
        shared
            .write()
            .expect("poisoned")
            .edit(content.len()..content.len(), "!");

        assert_eq!(
            [inserted, block_rows(&mut map)],
            [rows.clone(), rows],
            "{content:?} after the insert, then after typing on its row"
        );
    }
}

/// An inlay's newline can open a row in a line, and a block below the line
/// stands under that row too.
///
/// The last two cases hide the break between the two lines. A layout draws one
/// of its own in its place, which ends the line as the hidden one did. Without
/// one, the next line shares the last row and the block stands under both.
#[test]
fn a_block_below_a_line_stands_under_the_rows_an_inlay_opens_in_it() {
    let rows = |below: u32, (offset, text): (usize, &str), break_hidden: bool| {
        let mut map = create_display_map("abc\nxyz");
        let inlay = hint_at(&map, offset, text);
        map.splice_inlays(Vec::new(), vec![inlay]);
        if break_hidden {
            let line_break = Point::new(0, 3)..Point::new(1, 0);
            map.fold_with(vec![(line_break, empty_placeholder())]);
        }
        map.snapshot();

        map.insert_blocks(vec![BlockProperties::from_text(
            BlockPlacement::Below(below),
            vec!["block".to_string()],
            BlockStyle::Fixed,
        )]);
        display_rows(&mut map)
    };

    assert_eq!(
        [
            rows(0, (1, "\n  "), false),
            rows(0, (3, ":\nhint"), false),
            rows(1, (7, ":\nhint"), false),
            rows(0, (3, "\n  "), true),
            rows(0, (1, "\n  "), true),
        ],
        [
            vec!["a", "  bc", "block", "xyz"],
            vec!["abc:", "hint", "block", "xyz"],
            vec!["abc", "xyz:", "hint", "block"],
            vec!["abc", "block", "  xyz"],
            vec!["a", "  bcxyz", "block"],
        ],
    );
}

/// A block shows once, in its place, when a change meets the rows beside it.
///
/// A fold that joins lines, a hint that breaks one, and an edit that moves a
/// line break each move the place of a block whose own row no edit covers.
#[test]
fn a_block_beside_a_changed_row_shows_once() {
    enum Change {
        Block(BlockPlacement),
        /// Newline hints at these places, in place of any before them.
        Break(&'static [(u32, u32)]),
        Fold(Range<(u32, u32)>),
        Edit(Range<usize>, &'static str),
    }

    let above = |row| Change::Block(BlockPlacement::Above(row));
    let below = |row| Change::Block(BlockPlacement::Below(row));
    let near = |row| Change::Block(BlockPlacement::Near(row));
    let hide = |start, end| Change::Block(BlockPlacement::Replace { start, end });

    for (changes, expected) in [
        (
            vec![below(0), below(1), Change::Fold((0, 1)..(1, 1))],
            vec!["ad", "block0", "block1", "ef", "gh"],
        ),
        (
            vec![near(0), above(1), Change::Edit(2..2, "\n")],
            vec!["ab", "block0", "", "block1", "cd", "ef", "gh"],
        ),
        (
            vec![below(0), Change::Break(&[(0, 1)]), Change::Break(&[])],
            vec!["ab", "block0", "cd", "ef", "gh"],
        ),
        (
            vec![Change::Fold((1, 0)..(2, 0)), below(1)],
            vec!["ab", "ef", "block0", "gh"],
        ),
        (
            vec![
                Change::Fold((2, 1)..(3, 0)),
                above(3),
                Change::Break(&[(1, 0)]),
            ],
            vec!["ab", "", "cd", "block0", "egh"],
        ),
        (
            vec![near(2), above(2), Change::Break(&[(0, 1), (2, 1)])],
            vec!["a", "b", "cd", "block1", "e", "block0", "f", "gh"],
        ),
        (
            vec![above(1), above(2), Change::Break(&[(0, 1), (2, 1)])],
            vec!["a", "b", "block0", "cd", "block1", "e", "f", "gh"],
        ),
        (
            vec![above(2), Change::Break(&[(2, 1)]), below(0)],
            vec!["ab", "block1", "cd", "block0", "e", "f", "gh"],
        ),
        (
            vec![above(1), hide(1, 2), Change::Break(&[(0, 1)])],
            vec!["a", "b", "block1", "gh"],
        ),
        (
            vec![below(0), Change::Break(&[(1, 1)]), Change::Edit(2..3, "")],
            vec!["abc", "d", "block0", "ef", "gh"],
        ),
        (
            vec![
                near(0),
                below(0),
                Change::Break(&[(0, 2)]),
                Change::Edit(1..1, "\n"),
            ],
            vec!["a", "block0", "block1", "b", "", "cd", "ef", "gh"],
        ),
        (
            vec![
                below(0),
                below(1),
                Change::Fold((0, 1)..(1, 1)),
                Change::Break(&[(1, 2)]),
                Change::Edit(1..4, "q\nq"),
            ],
            vec!["aq", "block0", "block1", "qd", "", "ef", "gh"],
        ),
    ] {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            "ab\ncd\nef\ngh",
        )));
        let multi = MultiBuffer::singleton(shared.clone());
        let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());
        let (mut rows, mut blocks, mut hints) = (display_rows(&mut map), 0, Vec::new());

        for change in changes {
            match change {
                Change::Block(placement) => {
                    map.insert_blocks(vec![BlockProperties::from_text(
                        placement,
                        vec![format!("block{blocks}")],
                        BlockStyle::Fixed,
                    )]);
                    blocks += 1;
                },
                Change::Break(places) => {
                    let text = map.buffer_snapshot();
                    let breaks = places
                        .iter()
                        .map(|&(row, column)| {
                            let offset = text.rope().point_to_offset(Point::new(row, column));
                            let anchor = text.anchor_at(offset, stoat_text::Bias::Left);
                            (anchor, "\n".to_string(), InlayKind::Hint)
                        })
                        .collect();
                    hints = map.splice_inlays(hints, breaks);
                },
                Change::Fold(Range { start, end }) => {
                    let range = Point::new(start.0, start.1)..Point::new(end.0, end.1);
                    map.fold_with(vec![(range, empty_placeholder())]);
                },
                Change::Edit(range, text) => {
                    shared.write().expect("poisoned").edit(range, text);
                },
            }
            rows = display_rows(&mut map);
        }
        assert_eq!(rows, expected);
    }
}

/// Many blocks shifted by one edit land where a from-scratch build puts them.
///
/// Where a single block ends up is a weak check. A sync that leaves the
/// transform tree stale can still get one block right. Comparing every row of
/// an incrementally-synced map against a map built fresh over the same final
/// text is what pins the tree itself, and it is the shape that catches a
/// block silently dropped at a rebuild region's boundary.
#[test]
fn many_blocks_shifted_by_an_edit_match_a_fresh_build() {
    let text: String = (0..60).map(|i| format!("line{i}\n")).collect();

    // Anchored below row 5 and up, so the edit at the top slides every one
    // of them and collapses none. A block inside the edited range has its
    // own behaviour, covered by the sibling tests.
    let blocks_at = |shift: u32| -> Vec<BlockProperties> {
        (5..55)
            .map(|i| {
                BlockProperties::from_text(
                    BlockPlacement::Below(i + shift),
                    vec![format!("marker{i}")],
                    BlockStyle::Fixed,
                )
            })
            .collect()
    };

    let rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| match snapshot.classify_row(row) {
                BlockRowKind::BufferRow { buffer_row } => format!("buf{buffer_row}"),
                BlockRowKind::Block { block, line_index } => block.get_line(line_index).to_string(),
            })
            .collect::<Vec<_>>()
    };

    let fresh = |content: &str, shift: u32| {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            content,
        )));
        let multi = MultiBuffer::singleton(shared);
        let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());
        map.insert_blocks(blocks_at(shift));
        rows(&mut map)
    };

    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.insert_blocks(blocks_at(0));
    assert_eq!(rows(&mut display_map), fresh(&text, 0), "before any edit");

    shared.write().expect("poisoned").edit(0..0, "a\nb\nc\n");
    let inserted = format!("a\nb\nc\n{text}");
    assert_eq!(
        rows(&mut display_map),
        fresh(&inserted, 3),
        "three rows inserted above all 50 blocks, which carry down three rows",
    );

    shared.write().expect("poisoned").edit(0..6, "");
    assert_eq!(
        rows(&mut display_map),
        fresh(&text, 0),
        "and removed again, back to the original",
    );
}

/// Typing inside a line rewrites one row in place, so no block moves and the
/// carry never runs.
#[test]
fn typing_inside_a_line_moves_no_block() {
    assert_typing_moves_no_block(&[3]);
}

/// Two cursors typing on two rows hand one sync two one-row edits, and neither
/// moves a block.
#[test]
fn typing_inside_two_lines_moves_no_block() {
    assert_typing_moves_no_block(&[3, 20]);
}

/// Type one char at the start of each of `rows` before one snapshot, over a
/// buffer with 40 blocks below rows 5 to 44.
///
/// Every block keeps its id and placement, and the rows match a fresh build
/// over the edited text. The carry's row buffer stays unallocated, which is
/// what shows that no carry ran, since the placements come out the same
/// either way.
fn assert_typing_moves_no_block(rows: &[u32]) {
    let text: String = (0..60).map(|i| format!("line{i}\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    padding_blocks(&mut display_map, 40);
    display_map.snapshot();

    let placements = |map: &DisplayMap| {
        map.block_map
            .custom_blocks
            .iter()
            .map(|block| (block.0.id, block.0.placement))
            .collect::<Vec<_>>()
    };
    let before = placements(&display_map);

    // From the last row up, so each earlier offset still names its row.
    for &row in rows.iter().rev() {
        let offset: usize = text
            .lines()
            .take(row as usize)
            .map(|line| line.len() + 1)
            .sum();
        shared.write().expect("poisoned").edit(offset..offset, "x");
    }
    display_map.snapshot();

    let edited = shared.read().expect("poisoned").rope().to_string();
    let fresh_rows = {
        let fresh_buffer = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            &edited,
        )));
        let mut fresh = DisplayMap::new(
            MultiBuffer::singleton(fresh_buffer),
            test_executor(),
            crate::test_notify(),
        );
        padding_blocks(&mut fresh, 40);
        block_rows(&mut fresh)
    };
    assert_eq!(
        (
            placements(&display_map),
            display_map.block_map.carry_row_capacity(),
            block_rows(&mut display_map),
        ),
        (before, 0, fresh_rows),
        "every block keeps its id and placement, no carry ran, and the rows match a fresh build",
    );
}

/// Each display row as `buf<row>` for a buffer row or a block row's text.
fn block_rows(map: &mut DisplayMap) -> Vec<String> {
    let snapshot = map.snapshot();
    (0..snapshot.line_count())
        .map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { buffer_row } => format!("buf{buffer_row}"),
            BlockRowKind::Block { block, line_index } => block.get_line(line_index),
        })
        .collect()
}

/// An edit appending a row at the very end leaves the map the same length
/// as a fresh build.
///
/// The row patch each layer hands down says which rows changed and how many
/// replaced them. A region running to the end of the buffer has to count
/// the empty row after the final newline, which the accumulated position
/// stops short of, so a patch built from that position alone reports the
/// appended row as a same-size change and the layers above build one row
/// short.
#[test]
fn an_insert_at_the_buffer_end_adds_a_row() {
    let text: String = (0..5).map(|i| format!("line{i}\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi = MultiBuffer::singleton(shared.clone());
    let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());
    assert_eq!(
        map.snapshot().line_count(),
        6,
        "five lines and the empty one"
    );

    let len = shared.read().expect("poisoned").rope().len();
    shared.write().expect("poisoned").edit(len..len, "zz\n");

    let fresh_multi = MultiBuffer::singleton(shared.clone());
    let mut fresh = DisplayMap::new(fresh_multi, test_executor(), crate::test_notify());
    assert_eq!(
        map.snapshot().line_count(),
        fresh.snapshot().line_count(),
        "the appended row reaches the incremental map too",
    );
}

/// Splicing an inlay onto a row above a fold leaves the fold collapsed.
///
/// A splice reports the row it lands on as changed, and the region rebuilt
/// for it ends where the next row begins. A fold starting on exactly that
/// row sits outside the region, so the rebuild does not re-emit it and the
/// old transform tree is expected to carry it. The transform the cursor
/// rests on at that point is the fold's own placeholder, and re-emitting
/// what follows the region as ordinary text unfolds it.
#[test]
fn an_inlay_spliced_above_a_fold_leaves_it_folded() {
    let text: String = (0..30).map(|i| format!("line{i}\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi = MultiBuffer::singleton(shared.clone());
    let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());

    map.fold(vec![Point::new(5, 0)..Point::new(8, 0)]);
    let folded = map.snapshot().fold_snapshot().line_count();
    assert_eq!(folded, 28, "three rows collapsed out of thirty-one");

    let anchor = {
        let snap = map.multi_buffer.snapshot();
        let offset = snap.rope().point_to_offset(Point::new(4, 0));
        snap.anchor_at(offset, stoat_text::Bias::Left)
    };
    map.splice_inlays(
        Vec::new(),
        vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
    );

    assert_eq!(
        map.snapshot().fold_snapshot().line_count(),
        folded,
        "the inlay carries no newline, so no row is added or removed",
    );

    // The line count alone would pass a tree that lost the fold and gained
    // it back elsewhere, and it is the rows that reach the reader.
    let rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| snapshot.display_line(row))
            .collect::<Vec<_>>()
    };

    let fresh = |shared: &Arc<RwLock<TextBuffer>>| {
        let multi = MultiBuffer::singleton(shared.clone());
        let mut fresh = DisplayMap::new(multi, test_executor(), crate::test_notify());
        fresh.fold(vec![Point::new(5, 0)..Point::new(8, 0)]);
        fresh.splice_inlays(
            Vec::new(),
            vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
        );
        rows(&mut fresh)
    };
    assert_eq!(rows(&mut map), fresh(&shared), "against a fresh build");

    // An unfolded tree survives its own sync, so the divergence only
    // reaches the reader on the next one.
    let len = shared.read().expect("poisoned").rope().len();
    shared.write().expect("poisoned").edit(len..len, "tail\n");
    assert_eq!(rows(&mut map), fresh(&shared), "and after a later edit");
}

/// Hints spliced at both ends of a fold in one splice keep the rows below
/// the fold.
///
/// The rows rebuilt for the hint above the fold reach to the fold's last
/// row, over the hint inside it, which opens two rows. The old rows they
/// replace end two short of the new ones, and taking as many old rows as
/// new ones swallows the row after the fold.
#[test]
fn hints_spliced_at_both_ends_of_a_fold_keep_the_rows_below_it() {
    let text: String = (0..5).map(|i| format!("row{i} ab cd\n")).collect();
    let mut map = create_display_map(&text);
    map.fold(vec![Point::new(1, 6)..Point::new(3, 9)]);
    map.snapshot();

    let hints = {
        let snapshot = map.buffer_snapshot();
        let hint = |at: Point, bias: stoat_text::Bias, text: &str| {
            let offset = snapshot.rope().point_to_offset(at);
            (
                snapshot.anchor_at(offset, bias),
                text.to_string(),
                InlayKind::Hint,
            )
        };
        vec![
            hint(Point::new(1, 4), stoat_text::Bias::Right, ":h"),
            hint(Point::new(3, 0), stoat_text::Bias::Left, "\n\n "),
        ]
    };
    map.splice_inlays(Vec::new(), hints);

    let snapshot = map.snapshot();
    let rows: Vec<String> = (0..snapshot.line_count())
        .map(|row| snapshot.display_line(row))
        .collect();
    assert_eq!(rows, ["row0 ab cd", "row1:h a...d", "row4 ab cd", ""]);
}

/// A fold follows its text across an edit that removes a row above it
/// without changing the buffer's length.
///
/// Replacing a newline with an ordinary character costs the same bytes it
/// frees, so every offset after it stays exactly where it was while the row
/// it ended disappears and each later row shifts up by one. A fold is stored
/// by offset and resolved into rows, so this is the one edit shape that
/// leaves the stored form untouched and the resolved form moved.
#[test]
fn a_fold_below_a_byte_neutral_row_merge_moves_up_a_row() {
    let text: String = (0..30).map(|i| format!("line{i} words\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi = MultiBuffer::singleton(shared.clone());
    let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());

    map.fold(vec![Point::new(15, 0)..Point::new(16, 0)]);
    let before = map.snapshot();
    assert_eq!(
        before.line_count(),
        30,
        "one of thirty-one rows folded away"
    );

    // The newline ending row 2, overwritten in place.
    let at = {
        let snap = shared.read().expect("poisoned");
        snap.rope().point_to_offset(Point::new(3, 0)) - 1
    };
    let len_before = shared.read().expect("poisoned").rope().len();
    shared.write().expect("poisoned").edit(at..at + 1, "X");
    assert_eq!(
        shared.read().expect("poisoned").rope().len(),
        len_before,
        "the edit has to be byte-neutral or it proves nothing",
    );

    let rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| snapshot.display_line(row))
            .collect::<Vec<_>>()
    };

    let fresh_rows = {
        let multi = MultiBuffer::singleton(shared.clone());
        let mut fresh = DisplayMap::new(multi, test_executor(), crate::test_notify());
        fresh.fold(vec![Point::new(14, 0)..Point::new(15, 0)]);
        rows(&mut fresh)
    };
    assert_eq!(rows(&mut map), fresh_rows, "against a fresh build");
}

/// Two edits in one patch, the first ending where a replacement begins and
/// the second landing inside it, leave the block standing.
///
/// A region rebuild scans the blocks its rows cover and remembers where the
/// scan reached, so the next region in the same patch starts from there
/// rather than from the beginning. A block starting exactly at a region's
/// end is outside it, since the test is strict, but it is the next region
/// that owns it. Counting it as scanned leaves it owned by no region at
/// all, and a replacement is not carried over from the old tree either,
/// because the edit inside it consumed its transform.
#[test]
fn a_replacement_survives_an_edit_after_one_ending_at_its_start() {
    let text: String = (0..32).map(|i| format!("line{i} words\n")).collect();

    let block = || {
        vec![BlockProperties::from_text(
            BlockPlacement::Replace { start: 26, end: 28 },
            vec!["replacement".to_string()],
            BlockStyle::Fixed,
        )]
    };

    let rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| match snapshot.classify_row(row) {
                BlockRowKind::BufferRow { buffer_row } => format!("buf{buffer_row}"),
                BlockRowKind::Block { block, line_index } => block.get_line(line_index),
            })
            .collect::<Vec<_>>()
    };

    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi = MultiBuffer::singleton(shared.clone());
    let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());
    map.insert_blocks(block());
    map.snapshot();

    // Both land in one patch, so the second region's block scan starts
    // where the first region's left off. Same-size so no row moves.
    for row in [14u32, 27] {
        let at = {
            let snap = shared.read().expect("poisoned");
            snap.rope().point_to_offset(Point::new(row, 2))
        };
        shared.write().expect("poisoned").edit(at..at + 2, "QQ");
    }

    let fresh_rows = {
        let multi = MultiBuffer::singleton(shared.clone());
        let mut fresh = DisplayMap::new(multi, test_executor(), crate::test_notify());
        fresh.insert_blocks(block());
        rows(&mut fresh)
    };
    assert!(
        fresh_rows.contains(&"replacement".to_string()),
        "the fresh build has to show the block, or this proves nothing",
    );
    assert_eq!(rows(&mut map), fresh_rows, "against a fresh build");
}

/// An edit strictly inside a replacement's hidden rows leaves the block
/// standing.
///
/// Such an edit moves neither endpoint, so nothing carries the block over
/// and the region has to be rebuilt. The rebuild begins wherever the edit
/// does, which is inside the block, so the rows it hides get re-emitted as
/// ordinary text and the block itself is never put back.
#[test]
fn an_edit_inside_a_replacement_keeps_the_block() {
    let text: String = (0..10).map(|i| format!("line{i}\n")).collect();

    let block = || {
        vec![BlockProperties::from_text(
            BlockPlacement::Replace { start: 2, end: 6 },
            vec!["replacement".to_string()],
            BlockStyle::Fixed,
        )]
    };

    let rows = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .map(|row| match snapshot.classify_row(row) {
                BlockRowKind::BufferRow { buffer_row } => format!("buf{buffer_row}"),
                BlockRowKind::Block { block, line_index } => block.get_line(line_index).to_string(),
            })
            .collect::<Vec<_>>()
    };

    let fresh = |content: &str| {
        let shared = Arc::new(RwLock::new(TextBuffer::with_text(
            BufferId::new(0),
            content,
        )));
        let multi = MultiBuffer::singleton(shared);
        let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());
        map.insert_blocks(block());
        rows(&mut map)
    };

    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.insert_blocks(block());
    assert_eq!(rows(&mut display_map), fresh(&text), "before any edit");

    // Row 4 is the third of the five hidden rows, so this touches neither
    // endpoint of the replacement. Same length, so no row count changes.
    let edited = text.replace("line4", "LINE4");
    shared.write().expect("poisoned").edit(24..29, "LINE4");
    assert_eq!(
        rows(&mut display_map),
        fresh(&edited),
        "an edit between the replacement's endpoints leaves it standing",
    );
}

/// A block marks a row, not a row number, so an edit that moves the text
/// under it has to move the block with it. Otherwise it stays where the
/// row used to be and marks whatever slid into its place, and only the
/// block's owner re-inserting it can put it back.
#[test]
fn blocks_follow_the_row_they_mark_across_an_edit() {
    let text: String = (0..20).map(|i| format!("line{i}\n")).collect();
    let buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    display_map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(10),
        vec!["marker".to_string()],
        BlockStyle::Fixed,
    )]);

    let block_row = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        (0..snapshot.line_count())
            .find(|row| {
                matches!(
                    snapshot.classify_row(*row),
                    BlockRowKind::Block { block, line_index }
                        if block.get_line(line_index) == "marker"
                )
            })
            .expect("the marker block is rendered")
    };

    assert_eq!(
        block_row(&mut display_map),
        11,
        "below line10 to begin with"
    );

    shared.write().expect("poisoned").edit(0..0, "a\nb\nc\n");

    assert_eq!(
        block_row(&mut display_map),
        14,
        "three rows inserted above it push the block down with line10",
    );

    // "a\nb\nc\n" back off the front again.
    shared.write().expect("poisoned").edit(0..6, "");

    assert_eq!(
        block_row(&mut display_map),
        11,
        "deleting those rows pulls it back up",
    );
}

/// The rows a block was attached to can be replaced wholesale, leaving it
/// nothing to point at. It collapses to the start of the replacement rather
/// than keeping a row number that now belongs to unrelated text.
#[test]
fn a_block_inside_a_replaced_range_lands_at_the_replacement() {
    let text: String = (0..20).map(|i| format!("line{i}\n")).collect();
    let buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let rows = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    display_map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(10),
        vec!["marker".to_string()],
        BlockStyle::Fixed,
    )]);
    assert_eq!(display_map.snapshot().line_count(), 22);

    // Rows 8 through 12 replaced by a single line.
    let (start, end) = {
        let snapshot = rows.snapshot();
        let rope = snapshot.rope();
        (
            rope.point_to_offset(Point::new(8, 0)),
            rope.point_to_offset(Point::new(13, 0)),
        )
    };
    shared.write().expect("poisoned").edit(start..end, "only\n");

    let snapshot = display_map.snapshot();
    let block_row = (0..snapshot.line_count())
        .find(|row| {
            matches!(
                snapshot.classify_row(*row),
                BlockRowKind::Block { block, line_index }
                    if block.get_line(line_index) == "marker"
            )
        })
        .expect("the marker block is still rendered");

    assert_eq!(
        block_row, 9,
        "the block sits just below row 8, where its rows were replaced",
    );
}

/// A rewrite that keeps the row count still replaces the rows inside it, so a
/// block attached to one of them collapses to the rewrite's start, as it does
/// when the count changes.
#[test]
fn a_block_inside_a_same_height_rewrite_lands_at_its_start() {
    let text: String = (0..20).map(|i| format!("line{i}\n")).collect();
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    display_map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(10),
        vec!["marker".to_string()],
        BlockStyle::Fixed,
    )]);
    display_map.snapshot();

    // Rows 8 through 12 rewritten as five other lines.
    let offset = |row: usize| -> usize { text.lines().take(row).map(|line| line.len() + 1).sum() };
    shared
        .write()
        .expect("poisoned")
        .edit(offset(8)..offset(13), "a\nb\nc\nd\ne\n");

    let rows = block_rows(&mut display_map);
    assert_eq!(
        rows.iter().position(|row| row == "marker"),
        Some(9),
        "the block sits just below row 8, where its rows were rewritten",
    );
}

#[test]
fn max_point() {
    let mut display_map = create_display_map("short\nlonger line\nx");
    let snapshot = display_map.snapshot();

    let max = snapshot.max_point();
    assert_eq!(max.row, 2);
    assert_eq!(max.column, 1);
}

#[test]
fn display_row_default() {
    let row = DisplayRow::default();
    assert_eq!(row.0, 0);
}

#[test]
fn line_count_includes_deleted() {
    let base = "line1\ndeleted\nline2";
    let diff = make_diff_with_deletion(0, base, 6..13, 1);
    let mut display_map = create_display_map_with_diff("line1\nline2", diff);
    let snapshot = display_map.snapshot();

    assert_eq!(snapshot.line_count(), 3);
    assert_eq!(snapshot.buffer_line_count(), 2);
}

#[test]
fn deleted_blocks_hidden_when_flag_off() {
    let base = "line1\ndeleted\nline2";
    let diff = make_diff_with_deletion(0, base, 6..13, 1);
    let mut buffer = TextBuffer::with_text(BufferId::new(0), "line1\nline2");
    buffer.diff_map = Some(diff);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    let snapshot = display_map.snapshot();

    assert_eq!(
        snapshot.line_count(),
        snapshot.buffer_line_count(),
        "with show_deleted_blocks off, a deletion diff splices no block rows",
    );
}

#[test]
fn classify_deleted_row() {
    let base = "line1\ndeleted\nline2";
    let diff = make_diff_with_deletion(0, base, 6..13, 1);
    let mut display_map = create_display_map_with_diff("line1\nline2", diff);
    let snapshot = display_map.snapshot();

    match snapshot.classify_row(1) {
        BlockRowKind::Block { block, line_index } => {
            assert_eq!(block.get_line(line_index), "deleted");
        },
        _ => panic!("expected block"),
    }
}

#[test]
fn roundtrip_with_tabs() {
    let mut display_map = create_display_map("\thello");
    let snapshot = display_map.snapshot();

    let display = snapshot.buffer_to_display(Point::new(0, 1));
    assert_eq!(display, DisplayPoint::new(0, 4));

    let back = snapshot.display_to_buffer(display).unwrap();
    assert_eq!(back, Point::new(0, 1));

    let display5 = DisplayPoint::new(0, 5);
    let back5 = snapshot.display_to_buffer(display5).unwrap();
    assert_eq!(back5, Point::new(0, 2));
}

#[test]
fn roundtrip_with_folds() {
    let mut display_map = create_display_map("fn main() {\n    body;\n}");
    display_map.fold(vec![Point::new(0, 11)..Point::new(2, 0)]);
    let snapshot = display_map.snapshot();

    let display = snapshot.buffer_to_display(Point::new(2, 1));
    let back = snapshot.display_to_buffer(display).unwrap();
    assert_eq!(back, Point::new(2, 1));
}

#[test]
fn line_len_display() {
    let mut display_map = create_display_map("\thello\nworld");
    let snapshot = display_map.snapshot();

    assert_eq!(snapshot.line_len(0), 9);
    assert_eq!(snapshot.line_len(1), 5);
}

#[test]
fn clip_point_clamps() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("hello\nhi");
    let snapshot = display_map.snapshot();

    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(0, 100), Bias::Left),
        DisplayPoint::new(0, 5)
    );
    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(10, 0), Bias::Left),
        DisplayPoint::new(1, 0)
    );
}

#[test]
fn clip_point_moves_off_a_fold_placeholder() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("fn main() {\n    body;\n}");
    display_map.toggle_fold(vec![Point::new(0, 11)..Point::new(2, 0)]);
    let snapshot = display_map.snapshot();

    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(0, 12), Bias::Left),
        DisplayPoint::new(0, 11),
        "a column inside the placeholder falls back to where the fold opens",
    );
    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(0, 12), Bias::Right),
        DisplayPoint::new(0, 14),
        "and forward to the character the fold closes before",
    );
}

#[test]
fn clip_point_moves_off_a_tab_expansion() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("\thello");
    let snapshot = display_map.snapshot();

    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(0, 2), Bias::Left),
        DisplayPoint::new(0, 0),
        "a column among the tab's cells falls back to the tab",
    );
    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(0, 2), Bias::Right),
        DisplayPoint::new(0, 4),
        "and forward to the stop it runs to",
    );
}

#[test]
fn clip_point_moves_out_of_the_soft_wrap_indent() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("    hello world example text");
    display_map.set_wrap_width(Some(12));
    let snapshot = display_map.snapshot();

    let indent = snapshot.soft_wrap_indent(1);
    assert!(indent > 0, "the continuation row carries an indent");
    assert_eq!(
        snapshot.clip_point(DisplayPoint::new(1, 0), Bias::Left),
        DisplayPoint::new(1, indent),
        "the margin holds no text, so a column in it clamps to the first cell",
    );
}

/// In a canonical layout an indented row opens with a layout inlay's blanks,
/// so a step up from the row below one asks for a column among them. The clip
/// lands on the indented row's first caret, after the blanks, and not on the
/// end of the row the inlay starts on.
#[test]
fn a_step_up_from_a_layout_row_lands_on_the_row_above_it() {
    use stoat_text::Bias;
    let snapshot = layout_indented_abc().snapshot();

    let landed = snapshot.clip_point(DisplayPoint::new(1, 0), Bias::Left);
    assert_eq!(
        (landed, snapshot.display_to_buffer(landed)),
        (DisplayPoint::new(1, 2), Some(Point::new(0, 1))),
        "row 1 holds the first inlay's blanks and then b",
    );
}

/// A stream that opens on a layout row, as a viewport scrolled to the row
/// does, emits the row's blanks. Soft wrap is on because a wrapped stream
/// opens a row at its first column's clip, which lands past the blanks.
#[test]
fn a_stream_opening_on_a_layout_row_emits_its_blanks() {
    let mut display_map = layout_indented_abc();
    display_map.set_wrap_width(Some(12));
    let snapshot = display_map.snapshot();
    let text = |rows: Range<u32>| -> String {
        snapshot
            .highlighted_chunks(rows)
            .map(|chunk| chunk.text.to_string())
            .collect()
    };

    assert_eq!(
        [text(0..3), text(1..3), text(2..3)],
        ["a\n  b\n  c", "  b\n  c", "  c"],
    );
}

/// A display map over `abc` that sets `b` and `c` on rows of their own, each
/// behind a layout inlay of a newline and two blanks.
fn layout_indented_abc() -> DisplayMap {
    use stoat_text::Bias;
    let mut display_map = create_display_map("abc");
    let inlays = {
        let snap = display_map.multi_buffer.snapshot();
        [1, 2]
            .map(|offset| {
                (
                    snap.anchor_at(offset, Bias::Right),
                    "\n  ".to_string(),
                    InlayKind::Layout,
                )
            })
            .to_vec()
    };
    display_map.splice_inlays(Vec::new(), inlays);
    display_map
}

/// Clipping names a position the rest of the display map agrees exists.
/// A clipped point converts to a buffer point and back to itself, and
/// clipping it again leaves it alone.
#[test]
fn clip_point_settles_on_an_addressable_position() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("fn main() {\n\tbody;\n}");
    display_map.toggle_fold(vec![Point::new(1, 1)..Point::new(1, 5)]);
    let snapshot = display_map.snapshot();

    for row in 0..snapshot.line_count() {
        for column in 0..=snapshot.line_len(row) + 1 {
            for bias in [Bias::Left, Bias::Right] {
                let clipped = snapshot.clip_point(DisplayPoint::new(row, column), bias);
                assert_eq!(
                    snapshot.clip_point(clipped, bias),
                    clipped,
                    "clipping {row}:{column} again moves it",
                );

                let buffer_point = snapshot
                    .display_to_buffer(clipped)
                    .unwrap_or_else(|| panic!("{row}:{column} clips off the buffer"));
                assert_eq!(
                    snapshot.buffer_to_display(buffer_point),
                    clipped,
                    "{row}:{column} does not survive the buffer round trip",
                );
            }
        }
    }
}

#[test]
fn toggle_fold_folds_then_unfolds() {
    let mut display_map = create_display_map("fn main() {\n    body;\n}");
    let range = vec![Point::new(0, 11)..Point::new(2, 0)];

    display_map.toggle_fold(range.clone());
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.line_count(), 1);

    display_map.toggle_fold(range);
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.line_count(), 3);
}

/// The chunk stream is what every paint reads, so any change to how it is
/// walked has to leave it identical. Each layer contributes its own way for
/// a restart to differ from a continuation. A wrapped row splits mid-chunk,
/// a fold and a hint move the offsets the layers below are addressed by, and
/// a block interrupts the run entirely.
#[test]
fn the_chunk_stream_over_wraps_folds_inlays_and_blocks() {
    // Row 1 is indented, so its continuation rows carry a deeper indent than
    // the other rows' continuations. Row 3 is long enough to wrap after the
    // fold collapses part of it.
    let text = "fn alpha() { let x = 1; }\n\
                    \x20   indented line that wraps a few times\n\
                    short\n\
                    fn gamma() { let z = 3; } and more text\n";
    let buffer = TextBuffer::with_text(BufferId::new(0), text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let hint_at = {
        let snap = display_map.multi_buffer.snapshot();
        snap.anchor_at(
            snap.rope().point_to_offset(Point::new(0, 12)),
            stoat_text::Bias::Right,
        )
    };
    display_map.splice_inlays(
        Vec::new(),
        vec![(hint_at, ": u32".to_string(), InlayKind::Hint)],
    );
    display_map.fold(vec![Point::new(3, 12)..Point::new(3, 24)]);
    // Near anchors past row 1's first sub-row, where Below anchors past all of
    // them, so only Near puts the block inside the wrapped line's run.
    display_map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Near(1),
        vec!["a block row".to_string(), "and another".to_string()],
        BlockStyle::Fixed,
    )]);
    display_map.set_wrap_width(Some(14));

    let snapshot = display_map.snapshot();
    let stream: Vec<String> = snapshot
        .highlighted_chunks(0..snapshot.line_count())
        .map(|chunk| {
            format!(
                "{:?}{}{}{}",
                chunk.text,
                if chunk.is_inlay { " inlay" } else { "" },
                if chunk.is_tab { " tab" } else { "" },
                if chunk.is_wrap_mark { " wrap" } else { "" },
            )
        })
        .collect();

    assert_eq!(
        stream.join("\n"),
        [
            // Row 0 wraps mid-hint, so the hint arrives as two chunks
            // either side of the break. The hint's cells count toward the
            // width, filling the first sub-row exactly and pushing the rest
            // of the line onto a third. Each continuation opens with the
            // 4-cell indent, whose last two cells are the Wrap Mark and a
            // space.
            r#""fn alpha() {""#,
            r#"": " inlay"#,
            r#""\n""#,
            r#""  ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""u32" inlay"#,
            r#"" let x ""#,
            r#""\n""#,
            r#""  ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""= 1; }""#,
            r#""\n""#,
            // Row 1's first sub-row, then the block near it splitting it.
            r#""    indented ""#,
            r#""\n""#,
            r#""a block row""#,
            r#""\n""#,
            r#""and another""#,
            r#""\n""#,
            // Its remaining sub-rows, each opening with the line's indent plus
            // four, capped at half the width.
            r#""     ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""line ""#,
            r#""\n""#,
            r#""     ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""that ""#,
            r#""\n""#,
            r#""     ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""wraps ""#,
            r#""\n""#,
            r#""     ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""a few ""#,
            r#""\n""#,
            r#""     ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""times""#,
            r#""\n""#,
            r#""short""#,
            r#""\n""#,
            // Row 3, whose fold placeholder is a chunk of its own.
            r#""fn gamma() ""#,
            r#""\n""#,
            r#""  ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""{""#,
            r#""...""#,
            r#""} and ""#,
            r#""\n""#,
            r#""  ""#,
            "\"\u{21b3}\" wrap",
            r#"" ""#,
            r#""more text""#,
            r#""\n""#,
        ]
        .join("\n"),
    );
}

/// A row's measured width is the width of the row that gets painted.
///
/// Every caret position, wrap break and horizontal scroll bound is derived
/// from the measurement, while what the user sees comes from the chunks. If
/// the two disagree the caret sits some number of cells away from its own
/// character, and the disagreement is invisible until something is wide:
/// each layer between them can widen a row, so the fixture carries one of
/// each.
#[test]
fn every_row_measures_the_width_it_paints() {
    // A tab, a hint, a fold, glyphs two cells wide, and a line long enough
    // to wrap. Row 2 puts the hint and the fold on one row so their offsets
    // compound.
    let text = "\tfn alpha() {}\n\
                    \u{4e00}\u{4e01} wide glyphs here\n\
                    fn beta() { let y = 2; } trailing words to force a wrap\n";
    let buffer = TextBuffer::with_text(BufferId::new(0), text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let hint_at = {
        let snap = display_map.multi_buffer.snapshot();
        snap.anchor_at(
            snap.rope().point_to_offset(Point::new(2, 9)),
            stoat_text::Bias::Right,
        )
    };
    display_map.splice_inlays(
        Vec::new(),
        vec![(hint_at, ": u32".to_string(), InlayKind::Hint)],
    );
    display_map.fold(vec![Point::new(2, 11)..Point::new(2, 24)]);
    display_map.set_wrap_width(Some(16));

    let snapshot = display_map.snapshot();
    let painted = |row: u32| -> u32 {
        snapshot
            .highlighted_chunks(row..row + 1)
            .map(|chunk| {
                chunk
                    .text
                    .chars()
                    .filter(|&ch| ch != '\n')
                    .map(display_width)
                    .sum::<u32>()
            })
            .sum()
    };

    let measured: Vec<u32> = (0..snapshot.line_count())
        .map(|row| snapshot.line_len(row))
        .collect();
    assert_eq!(
        measured,
        (0..snapshot.line_count()).map(painted).collect::<Vec<_>>(),
        "each row's measured width is the width of the cells drawn on it",
    );
}

#[test]
fn wrap_width_none_by_default() {
    let mut display_map = create_display_map("hello");
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.wrap_width(), None);
}

#[test]
fn wrap_width_after_set() {
    let mut display_map = create_display_map("hello");
    display_map.set_wrap_width(Some(40));
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.wrap_width(), Some(40));
}

/// A large edit batch hands its rewrap to the background and shows the
/// interpolated wrapping meanwhile, so long lines render unwrapped. The
/// settled result moves no buffer, fold, or inlay version, so it lands only
/// if the snapshot path re-syncs while the rewrap is outstanding.
#[test]
fn a_large_edit_settles_its_wrapping_without_another_edit() {
    let scheduler = Arc::new(TestScheduler::new());
    let executor = scheduler.executor();
    let redraw = Arc::new(tokio::sync::Notify::new());

    // Lines long enough to wrap several times each, and more than
    // WRAP_SYNC_THRESHOLD of them, so the edit takes the background path.
    let line = "the quick brown fox jumps over the lazy dog ".repeat(3);
    let pasted: String = std::iter::repeat_n(line.as_str(), 150)
        .collect::<Vec<_>>()
        .join("\n");

    let buffer = TextBuffer::with_text(BufferId::new(0), "start\n");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, executor.clone(), redraw.clone());
    display_map.set_wrap_width(Some(30));
    let before = display_map.snapshot().max_point().row;

    shared
        .write()
        .expect("poisoned")
        .edit(6..6, pasted.as_str());
    let interim = display_map.snapshot().max_point().row;
    assert!(
        display_map.wrap_map.background_pending(),
        "a 150-row paste must hand its rewrap to the background",
    );
    assert!(
        interim > before,
        "the interpolated snapshot still grows by the pasted rows",
    );

    scheduler.run_until_parked();
    assert!(
        notified_now(&redraw),
        "the settled rewrap must wake the run loop, since no version change will",
    );

    // No further edit arrives, so the next snapshot alone has to pick it up.
    let settled = display_map.snapshot().max_point().row;
    assert!(
        !display_map.wrap_map.background_pending(),
        "the finished rewrap must land on the next snapshot",
    );

    let mut fresh = {
        let buffer = TextBuffer::with_text(BufferId::new(0), &format!("start\n{pasted}"));
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        DisplayMap::new(multi_buffer, executor, crate::test_notify())
    };
    fresh.set_wrap_width(Some(30));
    assert_eq!(
        settled,
        // Settled, since a file this size defers its first wrap as well.
        settled_rows(&scheduler, &mut fresh),
        "the settled wrapping must match a from-scratch build",
    );
    assert!(
        settled > interim,
        "wrapping the pasted long lines adds rows the interpolation lacked",
    );
}

/// A display map over `lines` copies of a line long enough to wrap, plus
/// the scheduler driving its background work.
fn wrappable_display_map(lines: usize) -> (Arc<TestScheduler>, DisplayMap) {
    let scheduler = Arc::new(TestScheduler::new());
    let executor = scheduler.executor();
    let line = "the quick brown fox jumps over the lazy dog ".repeat(3);
    let text: String = std::iter::repeat_n(line.as_str(), lines)
        .collect::<Vec<_>>()
        .join("\n");
    let buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    (
        scheduler,
        DisplayMap::new(multi_buffer, executor, crate::test_notify()),
    )
}

/// Rows the same content wraps to at `width`, built from nothing.
///
/// Settled rather than taken straight from the first snapshot, since a file
/// this size hands its first wrap to the background too.
fn rows_at_width(lines: usize, width: u32) -> u32 {
    let (scheduler, mut display_map) = wrappable_display_map(lines);
    display_map.set_wrap_width(Some(width));
    settled_rows(&scheduler, &mut display_map)
}

/// The row count once no rewrap is outstanding.
///
/// Successive rewraps chain through the pending queue, so this drains and
/// re-syncs rather than assuming one pass.
fn settled_rows(scheduler: &Arc<TestScheduler>, display_map: &mut DisplayMap) -> u32 {
    for _ in 0..10 {
        scheduler.run_until_parked();
        display_map.snapshot();
        if !display_map.wrap_map.background_pending() {
            break;
        }
    }
    assert!(
        !display_map.wrap_map.background_pending(),
        "the wrapping never settled"
    );

    display_map.snapshot().max_point().row
}

/// The first width an editor gets arrives as a change from none, and that
/// used to be the one case wrapping ran inline. Opening a large file
/// therefore walked every character of it on the run loop before anything
/// could paint. It now shows the file unwrapped for a beat instead.
#[test]
fn a_large_files_first_wrap_goes_to_the_background() {
    const LINES: usize = 150;
    let (scheduler, mut display_map) = wrappable_display_map(LINES);
    let unwrapped = display_map.snapshot().max_point().row;

    display_map.set_wrap_width(Some(20));
    let first = display_map.snapshot().max_point().row;

    assert!(
        display_map.wrap_map.background_pending(),
        "a large file's first wrap must not run on the UI thread",
    );
    assert_eq!(
        first, unwrapped,
        "so the frame painted meanwhile is the unwrapped one",
    );

    assert_eq!(
        settled_rows(&scheduler, &mut display_map),
        rows_at_width(LINES, 20),
        "and the background result lands wrapped",
    );
}

/// A short file's walk is over before a frame is due, so showing it
/// unwrapped for a beat would be the worse trade and it still arrives
/// wrapped.
///
/// Two things keep it there, either of which suffices: the row threshold
/// refuses to defer, and `flush_edits` runs a small enough batch inline
/// even when something did. What the file shows is the same either way,
/// which is what this pins.
#[test]
fn a_small_files_first_wrap_still_happens_on_the_spot() {
    const LINES: usize = 20;
    let (_scheduler, mut display_map) = wrappable_display_map(LINES);
    let unwrapped = display_map.snapshot().max_point().row;

    display_map.set_wrap_width(Some(20));
    let first = display_map.snapshot().max_point().row;

    assert!(
        !display_map.wrap_map.background_pending(),
        "a small file's first wrap has nothing to defer",
    );
    assert!(
        first > unwrapped,
        "and its first frame is already wrapped, at {first} rows from {unwrapped}",
    );
}

/// Dragging a pane edge emits a width change per resize event, and
/// rewrapping a large file is the same O(file) walk a large edit batch
/// already defers, so it must not run on the UI thread either.
#[test]
fn a_wide_files_width_change_rewraps_in_the_background() {
    const LINES: usize = 150;
    let (scheduler, mut display_map) = wrappable_display_map(LINES);
    // Settled first, so the width change below is the subject rather than
    // the first wrap this file also defers.
    display_map.set_wrap_width(Some(60));
    let at_60 = settled_rows(&scheduler, &mut display_map);

    display_map.set_wrap_width(Some(20));
    let interim = display_map.snapshot().max_point().row;
    assert!(
        display_map.wrap_map.background_pending(),
        "a large file's width change must not rewrap on the UI thread",
    );
    assert_eq!(
        interim, at_60,
        "the immediate snapshot still carries the previous width's wrapping",
    );

    scheduler.run_until_parked();
    let settled = display_map.snapshot().max_point().row;
    assert!(
        !display_map.wrap_map.background_pending(),
        "the finished rewrap lands on the next snapshot",
    );
    assert_eq!(
        settled,
        rows_at_width(LINES, 20),
        "the settled wrapping matches a from-scratch build at the new width",
    );
    assert!(settled > at_60, "a narrower width wraps into more rows");
}

/// Below the threshold the inline rebuild is cheaper than a task, so the
/// new width has to be on screen the moment it is set.
#[test]
fn a_small_files_width_change_rewraps_synchronously() {
    const LINES: usize = 4;
    let (_scheduler, mut display_map) = wrappable_display_map(LINES);
    display_map.set_wrap_width(Some(60));
    display_map.snapshot();

    display_map.set_wrap_width(Some(20));
    let rows = display_map.snapshot().max_point().row;
    assert!(
        !display_map.wrap_map.background_pending(),
        "a small file rewraps inline, leaving nothing outstanding",
    );
    assert_eq!(
        rows,
        rows_at_width(LINES, 20),
        "and the new width is already in the first snapshot after the change",
    );
}

/// The first rewrap lands at a width that is gone and starts the next one, so
/// the pending state alone hides that the rows moved.
#[test]
fn each_rewrap_that_lands_counts() {
    let (scheduler, mut display_map) = wrappable_display_map(150);
    display_map.set_wrap_width(Some(60));
    display_map.snapshot();
    display_map.set_wrap_width(Some(20));

    let landings = [(); 3].map(|()| {
        display_map.snapshot();
        scheduler.run_until_parked();
        (display_map.landed_rewraps(), display_map.rewrap_pending())
    });
    assert_eq!(landings, [(0, true), (1, true), (2, false)]);
}

/// A drag emits many widths in a row. Each intermediate one may be
/// abandoned, but the last must be what the display settles on.
#[test]
fn successive_width_changes_settle_on_the_last() {
    const LINES: usize = 150;
    let (scheduler, mut display_map) = wrappable_display_map(LINES);
    display_map.set_wrap_width(Some(60));
    display_map.snapshot();

    for width in [50, 40, 30, 20] {
        display_map.set_wrap_width(Some(width));
        display_map.snapshot();
    }

    // Successive rewraps chain through the pending queue, so drain and
    // re-sync until nothing is outstanding rather than assuming one pass.
    for _ in 0..10 {
        scheduler.run_until_parked();
        display_map.snapshot();
        if !display_map.wrap_map.background_pending() {
            break;
        }
    }

    assert!(
        !display_map.wrap_map.background_pending(),
        "the chain of width changes must converge",
    );
    assert_eq!(
        display_map.snapshot().max_point().row,
        rows_at_width(LINES, 20),
        "the display settles on the last width, not an abandoned one",
    );
}

/// Whether `notify` is holding a permit, without awaiting one.
///
/// `notify_one` stores a permit when nobody is waiting, so a `notified()`
/// future polled afterwards completes at once. Polling it a single time is
/// how a synchronous test observes that the wake happened.
fn notified_now(notify: &Arc<tokio::sync::Notify>) -> bool {
    let fut = pin!(notify.notified());
    let waker = futures::task::noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    fut.poll(&mut cx).is_ready()
}

#[test]
fn a_highlight_change_keeps_the_layers_it_did_not_touch() {
    // A parse installs a token channel on every keystroke in a highlighted
    // file, so this is the difference between a typed character paying the
    // five-layer pipeline once or twice.
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(
        BufferId::new(0),
        "fn alpha() {}\nfn beta() {}\n",
    )));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );

    let (tokens, interner) = {
        let snap = display_map.multi_buffer.snapshot();
        let mut interner = HighlightStyleInterner::default();
        let style = interner.push(HighlightStyle::default());
        let tokens: Arc<[SemanticTokenHighlight]> = [(3usize, 8usize)]
            .iter()
            .map(|&(start, end)| SemanticTokenHighlight {
                range: snap.anchor_at(start, stoat_text::Bias::Right)
                    ..snap.anchor_at(end, stoat_text::Bias::Left),
                style,
            })
            .collect();
        (tokens, Arc::new(interner))
    };

    // The block snapshot derefs through an Arc, so the address of what it
    // points at says whether the layers below were rebuilt or handed over.
    let layers = |snapshot: &DisplaySnapshot| std::ptr::from_ref(&*snapshot.block_snapshot);

    let before = display_map.snapshot();
    assert!(
        display_map
            .semantic_token_highlights
            .get(&BufferId::new(0))
            .is_none(),
        "nothing is installed yet",
    );

    display_map.set_semantic_token_highlights(BufferId::new(0), tokens, interner);
    let after = display_map.snapshot();

    assert_eq!(
        layers(&before),
        layers(&after),
        "no edit happened, so the layers are the same ones",
    );
    assert!(
        after
            .semantic_token_highlights
            .get(&BufferId::new(0))
            .is_some(),
        "and the snapshot carries the highlights that were installed",
    );
}

#[test]
fn an_unfold_that_removes_nothing_costs_no_wrap_rebuild() {
    // What the version bump actually buys downstream. A fold-version change
    // with no text edit alongside is WrapMap::sync's whole-file rebuild
    // condition, and the whole-range patch it emits invalidates the block
    // map and every render cache below it.
    let mut display_map = create_display_map("line0\nline1\nline2\nline3");
    let _ = display_map.snapshot();

    display_map.unfold(vec![Point::new(0, 0)..Point::new(3, 5)]);
    let wrap_edits = display_map.sync_through_wrap().wrap_edits;
    assert!(
        wrap_edits.is_empty(),
        "no fold was there to remove: {:?}",
        wrap_edits.edits(),
    );

    // The same call after a fold that does land reports the rebuild, so the
    // emptiness above is the unfold being a no-op rather than this sync
    // never reporting anything.
    display_map.fold(vec![Point::new(2, 0)..Point::new(2, 5)]);
    let wrap_edits = display_map.sync_through_wrap().wrap_edits;
    assert!(!wrap_edits.is_empty(), "a fold that lands rebuilds");
}

#[test]
fn is_line_folded_through_display() {
    let mut display_map = create_display_map("line0\nline1\nline2\nline3");
    display_map.fold(vec![Point::new(1, 0)..Point::new(2, 5)]);
    let snapshot = display_map.snapshot();
    assert!(!snapshot.is_line_folded(0));
    assert!(snapshot.is_line_folded(1));
    assert!(snapshot.is_line_folded(2));
    assert!(!snapshot.is_line_folded(3));
}

/// Three runs of blank space folded in one call under an empty placeholder
/// read as the one row they join. The ids follow the order of the ranges, not
/// the text's, so dropping the first id brings back the middle run alone.
#[test]
fn fold_anchored_hides_each_range_under_the_one_placeholder() {
    let mut display_map = create_display_map("[1,\n  2,\n  3\n]");
    let ranges = {
        let snap = display_map.multi_buffer.snapshot();
        [
            Point::new(1, 4)..Point::new(2, 2),
            Point::new(0, 3)..Point::new(1, 2),
            Point::new(2, 3)..Point::new(3, 0),
        ]
        .map(|range| super::fold_anchors(&snap, range))
        .to_vec()
    };
    let ids = display_map.fold_anchored(ranges, empty_placeholder());
    let folded = display_rows(&mut display_map);

    display_map.retain_folds(|id, _| id != ids[0]);
    assert_eq!(
        [folded, display_rows(&mut display_map)],
        [vec!["[1,2,3]"], vec!["[1,2,", "  3]"]],
    );
}

/// Only the folds of the one tag go. A fold the reader made and a fold of
/// another tag stay, though all three sit on one row.
#[test]
fn remove_folds_tagged_leaves_other_folds() {
    struct Hidden;
    struct Other;
    let tagged = |tag| FoldPlaceholder {
        type_tag: Some(tag),
        ..empty_placeholder()
    };
    let mut display_map = create_display_map("a  b  c  d");
    display_map.fold_with(vec![
        (
            Point::new(0, 1)..Point::new(0, 3),
            tagged(TypeId::of::<Hidden>()),
        ),
        (
            Point::new(0, 4)..Point::new(0, 6),
            FoldPlaceholder::default(),
        ),
        (
            Point::new(0, 7)..Point::new(0, 9),
            tagged(TypeId::of::<Other>()),
        ),
    ]);
    let folded = display_rows(&mut display_map);

    display_map.remove_folds_tagged(TypeId::of::<Hidden>());
    assert_eq!(
        [folded, display_rows(&mut display_map)],
        [["ab...cd"], ["a  b...cd"]],
    );
}

/// The span answers for a hidden run's first and last byte, and not for the
/// byte past it or a byte under a fold that draws a placeholder.
#[test]
fn hidden_span_at_answers_only_inside_an_empty_fold() {
    let mut display_map = create_display_map("a  b  c");
    display_map.fold_with(vec![
        (Point::new(0, 1)..Point::new(0, 3), empty_placeholder()),
        (
            Point::new(0, 4)..Point::new(0, 6),
            FoldPlaceholder::default(),
        ),
    ]);
    let snapshot = display_map.snapshot();

    assert_eq!(
        [1, 2, 3, 5].map(|offset| snapshot.hidden_span_at(offset)),
        [Some(1..3), Some(1..3), None, None],
    );
}

/// A drawn fold answers at its start alone, and an empty fold over the same
/// bytes answers nowhere.
#[test]
fn crease_fold_tells_a_drawn_fold_from_an_empty_one_at_the_same_start() {
    let shown = |placeholder| {
        let mut display_map = create_display_map("a  b");
        display_map.fold_with(vec![(Point::new(0, 1)..Point::new(0, 3), placeholder)]);
        let snapshot = display_map.snapshot();
        [0, 1, 2, 3].map(|offset| snapshot.crease_fold(offset))
    };

    assert_eq!(
        [
            shown(FoldPlaceholder::default()),
            shown(empty_placeholder())
        ],
        [[None, Some(1), None, None], [None; 4]],
    );
}

/// The crease of the outer array starts at byte 1. A fold behind blanks at its
/// front stands for it, and a fold of the inner array or behind an item does
/// not, nor does one that hides the outer array's bracket too.
#[test]
fn crease_fold_answers_a_fold_behind_blanks_at_the_front_of_a_crease() {
    let fold_of = |fold: Range<u32>| {
        let mut display_map = create_display_map("[ [1], 2, 3 ]");
        display_map.fold(vec![Point::new(0, fold.start)..Point::new(0, fold.end)]);
        display_map.snapshot().crease_fold(1)
    };

    assert_eq!(
        [1..12, 2..12, 3..4, 7..12, 0..12].map(fold_of),
        [Some(1), Some(2), None, None, None],
    );
}

/// A fold inside another draws nothing, so the outer one answers for its bytes too.
#[test]
fn placeholder_over_answers_the_outermost_fold_over_an_offset() {
    let mut display_map = create_display_map("[ [1], 2, 3 ]");
    let fold = |range: Range<u32>| Point::new(0, range.start)..Point::new(0, range.end);
    display_map.fold(vec![fold(3..4), fold(1..12)]);
    let snapshot = display_map.snapshot();

    assert_eq!(
        [0, 1, 3, 11, 12].map(|offset| snapshot.placeholder_over(offset)),
        [None, Some(1), Some(1), Some(1), None],
    );
}

/// The parts hold each byte that no fold hides, whether the fold draws or not,
/// and a byte under two folds goes once. A value preview hides its value's
/// bytes. A line break that a layout sets where a fold starts moves no part.
#[test]
fn unfolded_parts_leave_out_the_bytes_under_a_fold() {
    let mut display_map = folded_line(
        "abcdefghijklmnop",
        vec![
            (2..6, FoldPlaceholder::default()),
            (3..5, empty_placeholder()),
            (8..10, empty_placeholder()),
            (9..12, FoldPlaceholder::default()),
        ],
    );
    let start = display_map
        .multi_buffer
        .snapshot()
        .anchor_at(2, stoat_text::Bias::Right);
    display_map.splice_inlays(
        Vec::new(),
        vec![(start, "\n  ".to_string(), InlayKind::Layout)],
    );
    display_map.set_value_previews(vec![(13..15, number("5"))]);
    let snapshot = display_map.snapshot();

    assert_eq!(
        [0..16, 1..9, 4..7, 6..8, 2..3, 9..11].map(|range| parts(&snapshot, range)),
        [
            vec![(0, 2), (6, 8), (12, 13), (15, 16)],
            vec![(1, 2), (6, 8)],
            vec![(6, 7)],
            vec![(6, 8)],
            vec![],
            vec![],
        ],
    );
}

/// A range with no byte in view keeps its place under a fold that draws
/// nothing, up to the first text that the fold hides. A fold that draws takes
/// the place of each such range it meets, one that starts before it too.
#[test]
fn a_range_with_no_byte_in_view_keeps_its_place_before_hidden_text() {
    let placed = |folds| {
        let snapshot = folded_line("a  b  c", folds).snapshot();
        [1..1, 2..2, 1..3, 2..4, 4..4, 4..6, 6..6].map(|range| parts(&snapshot, range))
    };
    let at = |offset| vec![(offset, offset)];
    let [draws, bare] = [FoldPlaceholder::default(), empty_placeholder()];

    assert_eq!(
        [
            placed(vec![(1..6, bare.clone())]),
            placed(vec![(1..6, draws.clone())]),
            placed(vec![(1..2, bare), (2..3, draws)]),
        ],
        [
            [at(1), at(2), at(1), vec![], vec![], vec![], at(6)],
            [vec![], vec![], vec![], vec![], vec![], vec![], at(6)],
            [
                at(1),
                vec![],
                vec![],
                vec![(3, 4)],
                at(4),
                vec![(4, 6)],
                at(6),
            ],
        ],
    );
}

/// Each preview that a range meets answers with the positions its own text runs
/// between, over the rows it wraps into. The line break that a layout sets
/// behind a value stays out of them, and a preview under another fold answers
/// nothing.
#[test]
fn previews_over_answer_where_each_drawn_preview_shows() {
    let mut display_map = folded_line("k 1 2 3 4", vec![(5..9, FoldPlaceholder::default())]);
    let behind = display_map
        .multi_buffer
        .snapshot()
        .anchor_at(3, stoat_text::Bias::Right);
    display_map.splice_inlays(
        Vec::new(),
        vec![(behind, "\n  ".to_string(), InlayKind::Layout)],
    );
    display_map.set_value_previews(vec![
        (2..3, string("aaa bbb")),
        (4..5, number("77")),
        (6..7, number("9")),
    ]);
    display_map.set_wrap_width(Some(10));
    let snapshot = display_map.snapshot();
    let at = DisplayPoint::new;
    let wrapped = (2..3, at(0, 2)..at(1, 8));

    assert_eq!(
        (
            snapshot.display_lines(0..3).collect::<Vec<_>>(),
            [0..9, 2..2, 3..3, 5..9].map(|range| snapshot.previews_over(range)),
        ),
        (
            ["k \"aaa ", "    bbb\"", "   77..."]
                .map(str::to_string)
                .to_vec(),
            [
                vec![wrapped.clone(), (4..5, at(2, 3)..at(2, 5))],
                vec![wrapped],
                vec![],
                vec![],
            ],
        ),
    );
}

/// The text of a value preview that is the one number `text`.
fn number(text: &str) -> PreviewText {
    PreviewText::new([(text, PreviewPart::Number)])
}

/// The text of a value preview that is the string `text` in its quotes.
fn string(text: &str) -> PreviewText {
    PreviewText::new([
        ("\"", PreviewPart::Quote),
        (text, PreviewPart::String),
        ("\"", PreviewPart::Quote),
    ])
}

/// A previewed value reads as the text that will replace it, with the rest of
/// its line after it, while the buffer keeps the file's bytes. The string's
/// quotes and its text draw as parts of their own under the fold the set
/// answered.
#[test]
fn a_value_preview_shows_its_text_in_place_of_the_value() {
    let text = "{\n  \"status\": \"shipped\",\n  \"id\": 7\n}";
    let mut display_map = create_display_map(text);
    let at = text.find("\"shipped\"").expect("the status");
    let ids = display_map.set_value_previews(vec![(at..at + 9, string("refunded"))]);
    let fold = Some(ChunkRendererId::Fold(ids[0].0));
    let part = |text: &str, part| (text.to_string(), fold, part);

    assert_eq!(
        (
            display_rows(&mut display_map).join("\n"),
            display_map.buffer_snapshot().text().to_string(),
            preview_chunks(&mut display_map),
        ),
        (
            text.replace("\"shipped\"", "\"refunded\""),
            text.to_string(),
            vec![
                vec![],
                vec![
                    part("\"", PreviewPart::Quote),
                    part("refunded", PreviewPart::String),
                    part("\"", PreviewPart::Quote),
                ],
                vec![],
                vec![],
            ],
        ),
    );
}

/// The text, renderer, and part of each chunk of `map` that draws a previewed
/// value, by display row.
fn preview_chunks(
    map: &mut DisplayMap,
) -> Vec<Vec<(String, Option<ChunkRendererId>, PreviewPart)>> {
    let snapshot = map.snapshot();
    (0..snapshot.line_count())
        .map(|row| {
            snapshot
                .chunks(row..row + 1, Highlights::default())
                .filter_map(|chunk| {
                    let part = chunk.preview?;
                    Some((chunk.text.to_string(), chunk.renderer.map(|r| r.id), part))
                })
                .collect()
        })
        .collect()
}

/// Each part of a previewed text draws as a chunk of its own under the fold of
/// its value. So it does on each row of a text that wraps, where the parts
/// change inside a row that starts in the middle of the text.
#[test]
fn a_value_preview_draws_each_kind_as_its_parts() {
    let list = [
        ("[", PreviewPart::Punct),
        ("-1", PreviewPart::Number),
        (", ", PreviewPart::Punct),
        ("\"", PreviewPart::Quote),
        ("q", PreviewPart::String),
        ("\\\"", PreviewPart::Escape),
        ("\"", PreviewPart::Quote),
        ("]", PreviewPart::Punct),
    ];
    let record = [
        ("{", PreviewPart::Punct),
        ("\"", PreviewPart::KeyQuote),
        ("k", PreviewPart::Key),
        ("\"", PreviewPart::KeyQuote),
        (": ", PreviewPart::Punct),
        ("null", PreviewPart::Literal),
        ("}", PreviewPart::Punct),
    ];

    let mut display_map = create_display_map("a b c");
    let ids = display_map.set_value_previews(vec![
        (0..1, PreviewText::new(list)),
        (2..3, PreviewText::new(record)),
    ]);
    let drawn = |fold: usize, parts: &[(&str, PreviewPart)]| -> Vec<_> {
        let fold = Some(ChunkRendererId::Fold(ids[fold].0));
        let parts = parts.iter();
        parts
            .map(|&(text, part)| (text.to_string(), fold, part))
            .collect()
    };
    let whole = preview_chunks(&mut display_map);
    display_map.set_wrap_width(Some(14));

    assert_eq!(
        [whole, preview_chunks(&mut display_map)],
        [
            vec![[drawn(0, &list), drawn(1, &record)].concat()],
            vec![
                drawn(0, &list),
                drawn(1, &record[..5]),
                drawn(1, &record[5..]),
            ],
        ],
    );
}

/// A wrap that cuts a previewed string keeps each piece's part, so the text
/// on the row after the cut draws as the string's text and its closing quote
/// as a quote.
#[test]
fn a_wrapped_preview_keeps_its_parts_on_each_row() {
    let mut display_map = create_display_map("k: v");
    display_map.set_wrap_width(Some(10));
    let ids = display_map.set_value_previews(vec![(3..4, string("aaaa bbbb"))]);
    let fold = Some(ChunkRendererId::Fold(ids[0].0));
    let part = |text: &str, part| (text.to_string(), fold, part);

    assert_eq!(
        preview_chunks(&mut display_map),
        [
            vec![
                part("\"", PreviewPart::Quote),
                part("aaaa ", PreviewPart::String),
            ],
            vec![
                part("bbbb", PreviewPart::String),
                part("\"", PreviewPart::Quote),
            ],
        ],
    );
}

/// A tab in a previewed string cuts the string's text, and the text on each
/// side of the tab keeps the string's part.
#[test]
fn a_tab_in_a_preview_keeps_the_string_part_around_it() {
    let mut display_map = create_display_map("v");
    let ids = display_map.set_value_previews(vec![(0..1, string("a\tb"))]);
    let fold = Some(ChunkRendererId::Fold(ids[0].0));
    let part = |text: &str, part| (text.to_string(), fold, part);

    assert_eq!(
        preview_chunks(&mut display_map),
        [[
            part("\"", PreviewPart::Quote),
            part("a", PreviewPart::String),
            part("b", PreviewPart::String),
            part("\"", PreviewPart::Quote),
        ]],
    );
}

/// A preview installed in the same sync as the shown ranges draws its parts in
/// the shown rows, as the preview shape of a hosted `set` installs both.
#[test]
fn a_preview_installed_with_shown_ranges_draws_its_parts() {
    let (_, mut map) = showing(&[(4, 6)]);
    let at = SEVEN.find("four").expect("row four");
    let ids = map.set_value_previews(vec![(at..at + 4, string("4"))]);
    let fold = Some(ChunkRendererId::Fold(ids[0].0));
    let part = |text: &str, part| (text.to_string(), fold, part);

    assert_eq!(
        (display_rows(&mut map), preview_chunks(&mut map)),
        (
            vec!["\"4\"".to_string(), "five".to_string()],
            vec![
                vec![
                    part("\"", PreviewPart::Quote),
                    part("4", PreviewPart::String),
                    part("\"", PreviewPart::Quote),
                ],
                vec![],
            ],
        ),
    );
}

/// Two previews that touch each show their own text, where touching folds
/// that merge show the first one's text alone.
#[test]
fn touching_previews_each_show_their_own_text() {
    let mut display_map = create_display_map("ab");
    display_map.set_value_previews(vec![(0..1, number("1")), (1..2, number("2"))]);
    assert_eq!(display_rows(&mut display_map), ["12"]);
}

/// A second set takes back the previews of the first, and an empty set takes
/// back every preview, so each value reads as the file holds it.
#[test]
fn setting_previews_again_replaces_the_earlier_ones() {
    let mut display_map = create_display_map("a: 1\nb: 2");
    let preview = |range: Range<usize>, text: &str| (range, number(text));
    display_map.set_value_previews(vec![preview(3..4, "5"), preview(8..9, "6")]);
    let shown = |map: &mut DisplayMap| display_rows(map).join("\n");
    let both = shown(&mut display_map);
    let second = display_map.set_value_previews(vec![preview(8..9, "7")]);
    let replaced = (shown(&mut display_map), preview_chunks(&mut display_map));
    display_map.set_value_previews(Vec::new());

    assert_eq!(
        (
            both,
            replaced,
            shown(&mut display_map),
            preview_chunks(&mut display_map),
        ),
        (
            "a: 5\nb: 6".to_string(),
            (
                "a: 1\nb: 7".to_string(),
                vec![
                    vec![],
                    vec![(
                        "7".to_string(),
                        Some(ChunkRendererId::Fold(second[0].0)),
                        PreviewPart::Number,
                    )],
                ],
            ),
            "a: 1\nb: 2".to_string(),
            vec![vec![], vec![]],
        ),
    );
}

/// A fold around a previewed value hides the preview with the rest of what it
/// folds, and stands once the previews clear. Opened, it shows the value the
/// file holds.
#[test]
fn an_enclosing_fold_survives_clearing_the_previews() {
    let mut display_map = create_display_map("{\n  \"a\": 1\n}");
    let container = Point::new(0, 1)..Point::new(2, 0);
    display_map.fold(vec![container.clone()]);
    display_map.set_value_previews(vec![(9..10, number("2"))]);
    let folded = display_rows(&mut display_map);
    display_map.set_value_previews(Vec::new());
    let cleared = display_rows(&mut display_map);
    display_map.unfold(vec![container]);

    assert_eq!(
        [folded, cleared, display_rows(&mut display_map)],
        [vec!["{...}"], vec!["{...}"], vec!["{", "  \"a\": 1", "}"]],
    );
}

/// A value previewed at the start of a folded crease leaves the crease
/// folded, whichever of the two comes first. The array reads as the crease
/// while the preview is set and once it clears, and the preview stands under
/// the crease, so opening the crease alone shows it.
///
/// Each map draws once before its folds go in, so they reach the incremental
/// sync.
#[test]
fn a_preview_at_a_crease_start_keeps_the_crease() {
    let crease = Point::new(0, 1)..Point::new(1, 2);
    let crease_alone = Point::new(1, 0)..Point::new(1, 1);
    let previews = || vec![(1..2, number("5"))];

    let mut preview_last = create_display_map("[1,\n 2]");
    let plain = display_rows(&mut preview_last);
    preview_last.fold(vec![crease.clone()]);
    preview_last.set_value_previews(previews());
    let previewed = display_rows(&mut preview_last);
    preview_last.set_value_previews(Vec::new());
    let cleared = display_rows(&mut preview_last);
    preview_last.unfold(vec![crease.clone()]);

    let mut crease_last = create_display_map("[1,\n 2]");
    display_rows(&mut crease_last);
    crease_last.set_value_previews(previews());
    crease_last.fold(vec![crease]);
    let folded = display_rows(&mut crease_last);
    crease_last.unfold(vec![crease_alone]);

    assert_eq!(
        [
            plain,
            previewed,
            cleared,
            display_rows(&mut preview_last),
            folded,
            display_rows(&mut crease_last),
        ],
        [
            vec!["[1,", " 2]"],
            vec!["[...]"],
            vec!["[...]"],
            vec!["[1,", " 2]"],
            vec!["[...]"],
            vec!["[5,", " 2]"],
        ],
    );
}

/// A value preview counts as no fold. No offset starts a fold that draws and
/// no row reads folded, so a toggle over the array folds it, and a fold that
/// starts past the preview folds the preview's row. Unfolds over the row leave
/// the preview, as does the toggle that opens the array.
#[test]
fn a_preview_reads_as_no_fold() {
    let reads = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        let shown: Vec<bool> = (0..3)
            .map(|at| snapshot.crease_fold(at).is_some())
            .collect();
        let folded: Vec<bool> = (0..2).map(|row| snapshot.is_line_folded(row)).collect();
        (shown, folded)
    };
    let mut display_map = create_display_map("[1,\n 2]");
    display_map.set_value_previews(vec![(1..2, number("5"))]);
    let previewed = reads(&mut display_map);

    let row = Point::new(0, 0)..Point::new(1, 0);
    display_map.unfold(vec![row.clone()]);
    let unfolded = display_rows(&mut display_map);
    display_map.unfold_drawn(vec![row]);
    let unfolded_drawn = display_rows(&mut display_map);

    let array = Point::new(0, 1)..Point::new(1, 2);
    display_map.toggle_fold(vec![array.clone()]);
    let toggled = display_rows(&mut display_map);
    display_map.toggle_fold(vec![array]);
    let reopened = display_rows(&mut display_map);
    display_map.fold(vec![Point::new(0, 2)..Point::new(1, 2)]);

    assert_eq!(
        [previewed, reads(&mut display_map)],
        [
            (vec![false; 3], vec![false; 2]),
            (vec![false, false, true], vec![true, true]),
        ],
        "fold reads",
    );
    assert_eq!(
        [unfolded, unfolded_drawn, toggled, reopened],
        [
            vec!["[5,", " 2]"],
            vec!["[5,", " 2]"],
            vec!["[...]"],
            vec!["[5,", " 2]"],
        ],
    );
}

/// Of folds an edit brings over the same text, the first installed draws, on
/// the sync after the edit and on every sync after that.
#[test]
fn the_first_installed_of_folds_over_the_same_text_draws() {
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(
        BufferId::new(0),
        "abcdefghij",
    )));
    let mut map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    let placeholder = |text: &str| FoldPlaceholder {
        text: Arc::from(text),
        ..FoldPlaceholder::default()
    };
    map.fold_with(vec![(Point::new(0, 5)..Point::new(0, 8), placeholder("A"))]);
    map.fold_with(vec![(Point::new(0, 2)..Point::new(0, 8), placeholder("B"))]);
    let apart = display_rows(&mut map);
    shared.write().expect("poisoned").edit(2..5, "");
    let together = display_rows(&mut map);
    shared.write().expect("poisoned").edit(0..0, "X");

    assert_eq!(
        [apart, together, display_rows(&mut map)],
        [["abBij"], ["abAij"], ["XabAij"]],
    );
}

/// Under shown ranges the folds sit in the joined text of the shown rows, and
/// the span still answers in the whole buffer's offsets. An offset on a hidden
/// row answers `None`, though the joined text would place it at the shown
/// fold's start.
#[test]
fn hidden_span_at_reads_real_offsets_under_shown_ranges() {
    let (_, mut map) = showing(&[(4, 6)]);
    map.fold_with(vec![(
        Point::new(4, 0)..Point::new(4, 2),
        empty_placeholder(),
    )]);
    let snapshot = map.snapshot();

    assert_eq!(
        [0, 19, 20, 21].map(|offset| snapshot.hidden_span_at(offset)),
        [None, Some(19..21), Some(19..21), None],
        "row four starts at offset 19",
    );
}

/// Under shown ranges the parts read the whole buffer's offsets, wherever a
/// range shows in the joined text, and a row's newline counts to its row. A
/// hidden row holds no fold, so its bytes answer whole.
#[test]
fn unfolded_parts_read_real_offsets_under_shown_ranges() {
    let (_, mut map) = showing(&[(4, 6), (0, 1)]);
    map.fold(vec![
        Point::new(0, 1)..Point::new(0, 3),
        Point::new(4, 0)..Point::new(4, 2),
    ]);
    let snapshot = map.snapshot();

    assert_eq!(
        [0..5, 19..23, 9..12].map(|range| parts(&snapshot, range)),
        [vec![(0, 1), (3, 5)], vec![(21, 23)], vec![(9, 12)]],
        "row four starts at offset 19",
    );
}

/// Under shown ranges each span reads the whole buffer's offsets, in the order
/// of the text wherever its range shows, and only the folds whose placeholder
/// the filter keeps answer.
#[test]
fn fold_spans_read_real_offsets_of_the_kept_folds() {
    let (_, mut map) = showing(&[(4, 6), (0, 1)]);
    map.fold_with(vec![
        (Point::new(4, 0)..Point::new(4, 2), empty_placeholder()),
        (
            Point::new(5, 1)..Point::new(5, 3),
            FoldPlaceholder::default(),
        ),
        (
            Point::new(0, 1)..Point::new(0, 3),
            FoldPlaceholder::default(),
        ),
    ]);
    let snapshot = map.snapshot();
    let (hidden_run, chipped) = (19..21, vec![1..3, 25..27]);

    assert_eq!(
        [
            snapshot.fold_spans(|placeholder| placeholder.text.is_empty()),
            snapshot.fold_spans(|placeholder| !placeholder.text.is_empty()),
        ],
        [vec![hidden_run], chipped],
        "rows four and five start at offsets 19 and 24",
    );
}

/// A crease opens on a row only where a fold of it would draw. One that
/// reaches from one shown range into another opens on none, and neither does
/// one over a hidden row, until the whole buffer shows.
#[test]
fn a_crease_past_its_shown_range_opens_on_no_row() {
    let (_, mut map) = showing(&[(0, 2), (4, 6)]);
    let whole = map.buffer_snapshot();
    map.insert_creases(
        [
            Point::new(1, 1)..Point::new(4, 2),
            Point::new(2, 1)..Point::new(2, 2),
            Point::new(4, 1)..Point::new(5, 2),
        ]
        .map(|range| {
            Crease::inline(
                super::fold_anchors(&whole, range),
                FoldPlaceholder::default(),
            )
        }),
    );
    let opened = |map: &mut DisplayMap| {
        let snapshot = map.snapshot();
        snapshot
            .crease_rows(0..snapshot.line_count())
            .into_iter()
            .map(|crease| (crease.row, crease.range))
            .collect::<Vec<_>>()
    };
    let under = opened(&mut map);
    map.clear_shown_ranges();

    assert_eq!(
        [under, opened(&mut map)],
        [
            vec![(2, 20..26)],
            vec![(1, 6..21), (2, 10..11), (4, 20..26)]
        ],
        "rows one, two, four, and five start at offsets 5, 9, 19, and 24",
    );
}

/// A placeholder that draws nothing, as a fold over blank space that a layout
/// hides takes.
fn empty_placeholder() -> FoldPlaceholder {
    FoldPlaceholder {
        text: Arc::from(""),
        ..FoldPlaceholder::default()
    }
}

/// A display map of the one line `text`, with each of `folds` over its
/// columns.
fn folded_line(text: &str, folds: Vec<(Range<u32>, FoldPlaceholder)>) -> DisplayMap {
    let at = |column| Point::new(0, column);
    let folds = folds
        .into_iter()
        .map(|(columns, placeholder)| (at(columns.start)..at(columns.end), placeholder));

    let mut display_map = create_display_map(text);
    display_map.fold_with(folds.collect());
    display_map
}

/// The start and the end of each of `snapshot`'s unfolded parts of `range`.
fn parts(snapshot: &DisplaySnapshot, range: Range<usize>) -> Vec<(usize, usize)> {
    let parts = snapshot.unfolded_parts(range).into_iter();
    parts.map(|part| (part.start, part.end)).collect()
}

/// Each display row's text, top to bottom.
fn display_rows(map: &mut DisplayMap) -> Vec<String> {
    let snapshot = map.snapshot();
    snapshot.display_lines(0..snapshot.line_count()).collect()
}

/// A layout draws blanks and line breaks as inlays at the edges of a value, and they
/// stay around the text that a preview draws in its place.
#[test]
fn a_preview_keeps_the_inlays_at_its_edges() {
    let mut map = create_display_map("{\"a\":1}");
    let inlays = vec![hint_at(&map, 5, " "), hint_at(&map, 6, "\n")];
    map.splice_inlays(Vec::new(), inlays);
    map.set_value_previews(vec![(5..6, number("9"))]);

    assert_eq!(display_rows(&mut map), ["{\"a\": 9", "}"]);
}

#[test]
fn buffer_chars_at_simple() {
    let mut display_map = create_display_map("hello");
    let snapshot = display_map.snapshot();
    let chars: Vec<(char, Point)> = snapshot.buffer_chars_at(Point::new(0, 0)).collect();
    assert_eq!(
        chars,
        vec![
            ('h', Point::new(0, 0)),
            ('e', Point::new(0, 1)),
            ('l', Point::new(0, 2)),
            ('l', Point::new(0, 3)),
            ('o', Point::new(0, 4)),
        ]
    );
}

#[test]
fn buffer_chars_at_multiline() {
    let mut display_map = create_display_map("ab\ncd");
    let snapshot = display_map.snapshot();
    let chars: Vec<(char, Point)> = snapshot.buffer_chars_at(Point::new(0, 0)).collect();
    assert_eq!(
        chars,
        vec![
            ('a', Point::new(0, 0)),
            ('b', Point::new(0, 1)),
            ('\n', Point::new(0, 2)),
            ('c', Point::new(1, 0)),
            ('d', Point::new(1, 1)),
        ]
    );
}

#[test]
fn reverse_buffer_chars_at_simple() {
    let mut display_map = create_display_map("hello");
    let snapshot = display_map.snapshot();
    let chars: Vec<(char, Point)> = snapshot.reverse_buffer_chars_at(Point::new(0, 5)).collect();
    assert_eq!(
        chars,
        vec![
            ('o', Point::new(0, 4)),
            ('l', Point::new(0, 3)),
            ('l', Point::new(0, 2)),
            ('e', Point::new(0, 1)),
            ('h', Point::new(0, 0)),
        ]
    );
}

#[test]
fn reverse_buffer_chars_at_multiline() {
    let mut display_map = create_display_map("ab\ncd");
    let snapshot = display_map.snapshot();
    let chars: Vec<(char, Point)> = snapshot.reverse_buffer_chars_at(Point::new(1, 2)).collect();
    assert_eq!(
        chars,
        vec![
            ('d', Point::new(1, 1)),
            ('c', Point::new(1, 0)),
            ('\n', Point::new(0, 2)),
            ('b', Point::new(0, 1)),
            ('a', Point::new(0, 0)),
        ]
    );
}

#[test]
fn prev_line_boundary_test() {
    let mut display_map = create_display_map("hello\nworld");
    let snapshot = display_map.snapshot();
    let (buf, display) = snapshot.prev_line_boundary(Point::new(1, 3));
    assert_eq!(buf, Point::new(1, 0));
    assert_eq!(display, DisplayPoint::new(1, 0));
}

#[test]
fn next_line_boundary_test() {
    let mut display_map = create_display_map("hello\nworld");
    let snapshot = display_map.snapshot();
    let (buf, display) = snapshot.next_line_boundary(Point::new(0, 2));
    assert_eq!(buf, Point::new(0, 5));
    assert_eq!(display, DisplayPoint::new(0, 5));
}

#[test]
fn clip_at_line_end_test() {
    let mut display_map = create_display_map("hello\nhi");
    let snapshot = display_map.snapshot();
    let clipped = snapshot.clip_at_line_end(DisplayPoint::new(0, 100));
    assert_eq!(clipped, DisplayPoint::new(0, 5));
}

#[test]
fn inlay_survives_compaction() {
    let buffer = TextBuffer::with_text(BufferId::new(0), "hello world");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let snap = display_map.multi_buffer.snapshot();
    let off = snap.rope().point_to_offset(Point::new(0, 5));
    let anchor = snap.anchor_at(off, stoat_text::Bias::Right);
    display_map.inlay_map.splice(
        &snap,
        Vec::new(),
        vec![(anchor, ": str".to_string(), InlayKind::Hint)],
    );

    for i in 0..10 {
        {
            let mut buf = shared.write().unwrap();
            let prefix = format!("{i}");
            buf.edit(0..0, &prefix);
        }
        let _ = display_map.snapshot();
    }

    let snapshot = display_map.snapshot();
    let inlay_snap = snapshot.inlay_snapshot();
    assert_eq!(
        inlay_snap.to_inlay_point(Point::new(0, 15)),
        InlayPoint::new(0, 20)
    );
}

#[test]
fn mid_line_inlay_keeps_trailing_buffer_text() {
    let buffer = TextBuffer::with_text(BufferId::new(0), "let x = 1\n");
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());

    let anchor = {
        let snap = display_map.multi_buffer.snapshot();
        let off = snap.rope().point_to_offset(Point::new(0, 5));
        snap.anchor_at(off, stoat_text::Bias::Left)
    };
    {
        let snap = display_map.multi_buffer.snapshot();
        display_map.inlay_map.splice(
            &snap,
            Vec::new(),
            vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
        );
    }

    let snapshot = display_map.snapshot();
    let chunks: Vec<_> = snapshot.highlighted_chunks(0..1).collect();
    let text: String = chunks.iter().map(|c| c.text.as_ref()).collect();
    assert_eq!(text, "let x: u32 = 1");
}

/// The rows a splice patches have to arrive intact at the far end of the
/// pipeline, where the fold, wrap, and block layers each sync against the
/// inlay patch rather than rebuilding. A hint landing deep in a file is
/// where a mis-scoped patch would leave the wrong row painted.
#[test]
fn a_spliced_hint_paints_through_every_layer() {
    // A fixed-width name puts the hint's column at the same place on every
    // row, so the assertions below name one column rather than three.
    let text: String = (0..200).map(|i| format!("let x{i:03} = {i}\n")).collect();
    let buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared);
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.snapshot();

    let hint_at = |display_map: &DisplayMap, row: u32| {
        let snap = display_map.multi_buffer.snapshot();
        let off = snap.rope().point_to_offset(Point::new(row, 8));
        snap.anchor_at(off, stoat_text::Bias::Left)
    };

    let row_text = |display_map: &mut DisplayMap, row: u32| -> String {
        let snapshot = display_map.snapshot();
        snapshot
            .highlighted_chunks(row..row + 1)
            .map(|chunk| chunk.text.to_string())
            .collect()
    };

    let anchor = hint_at(&display_map, 150);
    let ids = display_map.splice_inlays(
        Vec::new(),
        vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
    );
    assert_eq!(row_text(&mut display_map, 150), "let x150: u32 = 150");
    assert_eq!(row_text(&mut display_map, 149), "let x149 = 149");

    // Replacing the set is what an unchanged hint refresh looks like, and it
    // has to leave the same text behind.
    let anchor = hint_at(&display_map, 150);
    display_map.splice_inlays(ids, vec![(anchor, ": u32".to_string(), InlayKind::Hint)]);
    assert_eq!(row_text(&mut display_map, 150), "let x150: u32 = 150");
}

/// A splice resolves its offsets against the buffer as it stands, and the
/// inlay layer can only place them while its own text still reads the same.
/// An edit arriving first strands them, and the layer falls back to marking
/// every row for rebuild, which each layer downstream then repeats.
#[test]
fn an_edit_after_a_splice_rebuilds_only_the_rows_it_touched() {
    let text: String = (0..200).map(|i| format!("let x{i:03} = {i}\n")).collect();
    let buffer = TextBuffer::with_text(BufferId::new(0), &text);
    let shared = Arc::new(RwLock::new(buffer));
    let multi_buffer = MultiBuffer::singleton(shared.clone());
    let mut display_map = DisplayMap::new(multi_buffer, test_executor(), crate::test_notify());
    display_map.snapshot();

    let anchor = {
        let snap = display_map.multi_buffer.snapshot();
        let offset = snap.rope().point_to_offset(Point::new(150, 8));
        snap.anchor_at(offset, stoat_text::Bias::Left)
    };
    display_map.splice_inlays(
        Vec::new(),
        vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
    );

    shared.write().expect("poisoned").edit(0..0, "x");

    let WrapSync {
        snapshot: wrap_snapshot,
        wrap_edits,
        ..
    } = display_map.sync_through_wrap();
    assert!(!wrap_edits.is_empty(), "the edit itself must be reported");
    assert!(
        !wrap_edits
            .edits()
            .iter()
            .any(|edit| edit.new.contains(&150)),
        "an edit on the first row must not rebuild row 150: {:?}",
        wrap_edits.edits(),
    );
    let painted: String = wrap_snapshot
        .chunks(150..151, HighlightEndpoints::shared(Vec::new()))
        .map(|chunk| chunk.text.to_string())
        .collect();
    assert_eq!(
        painted, "let x150: u32 = 150",
        "the spliced hint survives the edit",
    );
}

#[test]
fn a_viewport_in_a_long_line_resolves_only_the_rows_it_shows() {
    use super::highlights::{HighlightKey, HighlightLayer, HighlightStyle};
    use stoat_text::Bias;

    const TOKEN_STRIDE: usize = 6;
    const WRAP_WIDTH: u32 = 10;
    const ROWS: u32 = 40;

    let text = "ab cd ".repeat(4000);
    let mut display_map = create_display_map(&text);
    display_map.set_wrap_width(Some(WRAP_WIDTH));

    let ranges = {
        let snap = display_map.multi_buffer.snapshot();
        (0..text.len() / TOKEN_STRIDE)
            .map(|i| {
                let start = i * TOKEN_STRIDE;
                snap.anchor_at(start, Bias::Right)..snap.anchor_at(start + 2, Bias::Left)
            })
            .collect()
    };
    let key = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    display_map.highlight_text(key, ranges, HighlightStyle::default());

    let snapshot = display_map.snapshot();
    assert!(
        snapshot.line_count() > ROWS * 4,
        "the line wraps into far more rows than the window shows",
    );

    // Two endpoints per token, and a window of ROWS rows at WRAP_WIDTH
    // columns shows at most ROWS * WRAP_WIDTH bytes of this ASCII text.
    let cap = 2 * (ROWS as usize * WRAP_WIDTH as usize / TOKEN_STRIDE + 2);
    let endpoints = snapshot.highlighted_endpoints(0..ROWS);

    assert!(
        endpoints.len() <= cap,
        "a window over {ROWS} rows resolved {} endpoints, over a cap of {cap}",
        endpoints.len(),
    );
    assert!(
        !endpoints.is_empty(),
        "the tokens the window does show still resolve",
    );
}

#[test]
fn soft_wrap_indent_exposed() {
    let mut display_map = create_display_map("    hello world foo");
    display_map.set_wrap_width(Some(8));
    let snapshot = display_map.snapshot();
    assert_eq!(snapshot.soft_wrap_indent(0), 0);
    if snapshot.line_count() > 1 {
        assert_eq!(snapshot.soft_wrap_indent(1), 4);
    }
}

#[test]
fn display_lines_empty_range() {
    let mut display_map = create_display_map("hello\nworld");
    let snapshot = display_map.snapshot();
    let lines: Vec<String> = snapshot.display_lines(0..0).collect();
    assert!(lines.is_empty());
}

#[test]
fn display_lines_multi_line() {
    let mut display_map = create_display_map("hello\nworld\nfoo");
    let snapshot = display_map.snapshot();
    let lines: Vec<String> = snapshot.display_lines(0..3).collect();
    assert_eq!(lines, vec!["hello", "world", "foo"]);
}

#[test]
fn cjk_wide_chars_display_width() {
    let mut display_map = create_display_map("ab\u{4f60}\u{597d}cd");
    let snapshot = display_map.snapshot();
    // "ab" = 2, "你" = 2, "好" = 2, "cd" = 2 => total 8
    assert_eq!(snapshot.line_len(0), 8);
}

#[test]
fn cjk_wrap_at_correct_column() {
    let mut display_map = create_display_map("ab\u{4f60}\u{597d}cd");
    display_map.set_wrap_width(Some(5));
    let snapshot = display_map.snapshot();
    // "ab你" = 4 cols and 好 overruns the row, so the line wraps after 你. A
    // continuation row holds 3 cols past its 2-col indent, so the rows after
    // the first hold "好c" and then "d".
    assert_eq!(snapshot.line_count(), 3);
}

#[test]
fn a_goal_column_walk_stops_at_a_multi_byte_rows_end() {
    use stoat_text::Bias;
    let mut display_map = create_display_map("aaaaaaaaaa\n\u{4f60}\ncccccccc");
    let snapshot = display_map.snapshot();

    for bias in [Bias::Left, Bias::Right] {
        assert_eq!(
            snapshot.buffer_column_at_visual(1, 10, bias),
            3,
            "a goal column past the row's end answers the row's own length, {bias:?}"
        );
    }
    assert_eq!(
        snapshot.visual_column(Point::new(1, 3)),
        2,
        "the row's one character spans three bytes and two cells"
    );
}

#[test]
fn write_display_line_matches_display_line() {
    let base = "line1\ndeleted\nline2";
    let diff = make_diff_with_deletion(0, base, 6..13, 1);
    let mut display_map = create_display_map_with_diff("line1\nline2", diff);
    let snapshot = display_map.snapshot();
    for row in 0..snapshot.line_count() {
        let expected = snapshot.display_line(row);
        let mut buf = String::new();
        snapshot.write_display_line(&mut buf, row);
        assert_eq!(buf, expected, "mismatch at row {row}");
    }
}

#[test]
fn chunks_match_display_lines() {
    let mut display_map = create_display_map("hello\nworld\nfoo bar");
    let snapshot = display_map.snapshot();
    let total = snapshot.line_count();

    let chunks: Vec<_> = snapshot.highlighted_chunks(0..total).collect();
    let from_chunks: String = chunks.iter().map(|c| c.text.as_ref()).collect();
    let from_lines: String = (0..total)
        .map(|r| snapshot.display_line(r))
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(from_chunks, from_lines);
}

#[test]
fn chunks_with_blocks_match_display_lines() {
    let diff = DiffMap::from_hunks(
        [DiffHunk {
            status: DiffHunkStatus::Deleted,
            unstaged_lines: std::iter::once(2..2).collect(),
            marked_rows: Vec::new(),
            relocated_rows: Vec::new(),
            buffer_start_line: 2,
            buffer_line_range: 2..2,
            base_byte_range: 0..7,
            anchor_range: None,
            token_detail: None,
        }],
        Some(Arc::new("deleted".to_string())),
    );
    let mut display_map = create_display_map_with_diff("aaa\nbbb\nccc", diff);
    let snapshot = display_map.snapshot();
    let total = snapshot.line_count();

    let chunks: Vec<_> = snapshot.highlighted_chunks(0..total).collect();
    let from_chunks: String = chunks.iter().map(|c| c.text.as_ref()).collect();
    let from_lines: String = (0..total)
        .map(|r| snapshot.display_line(r))
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(from_chunks, from_lines);
}

/// Swapping the interner reaches the painted chunks, not just the stored
/// channels.
///
/// Endpoints bake a resolved style and are cached across frames, so a swap
/// that updated the channels without invalidating that cache would leave
/// the old colors on screen. This drives the same cache across the swap.
#[test]
fn swapping_the_interner_repaints_through_the_endpoint_cache() {
    use crate::display_map::highlights::{
        HighlightStyle, HighlightStyleInterner, SemanticTokenHighlight,
    };
    use ratatui::style::Color;

    let interner_with = |color: Color| {
        let mut interner = HighlightStyleInterner::default();
        interner.push(HighlightStyle {
            foreground: Some(color),
            ..Default::default()
        });
        Arc::new(interner)
    };

    let mut display_map = create_display_map("let x = 1\n");
    let style_id = {
        let mut probe = HighlightStyleInterner::default();
        probe.push(HighlightStyle::default())
    };
    let token = {
        let snap = display_map.multi_buffer.snapshot();
        let start = snap.anchor_at(0, stoat_text::Bias::Right);
        let end = snap.anchor_at(3, stoat_text::Bias::Left);
        SemanticTokenHighlight {
            range: start..end,
            style: style_id,
        }
    };
    display_map.set_semantic_token_highlights(
        BufferId::new(0),
        Arc::from(vec![token]),
        interner_with(Color::Red),
    );

    let mut cache = None;
    let painted = |display_map: &mut DisplayMap, cache: &mut Option<_>| {
        let snapshot = display_map.snapshot();
        snapshot
            .highlighted_chunks_cached(0..1, cache)
            .filter_map(|chunk| chunk.highlight_style?.foreground)
            .collect::<Vec<_>>()
    };

    assert_eq!(painted(&mut display_map, &mut cache), vec![Color::Red]);

    display_map.swap_style_interner(&interner_with(Color::Blue));
    assert_eq!(
        painted(&mut display_map, &mut cache),
        vec![Color::Blue],
        "the cached endpoints are rebuilt against the new interner"
    );
}

/// A token install that finds no second reference to the channel map
/// changes no pointer, so a pointer check alone never sees it.
///
/// The second reference is the map's own cached snapshot, and several
/// setters drop it without moving any version. An install landing in that
/// window mutates the channel map in place, leaving every pointer the cache
/// compares equal to what it stored, so the fresh tokens go unpainted until
/// an edit or a scroll moves the buffer version or the visible range.
#[test]
fn a_token_install_holding_the_only_reference_still_repaints() {
    use crate::display_map::highlights::{
        HighlightStyle, HighlightStyleInterner, SemanticTokenHighlight,
    };
    use ratatui::style::Color;

    let interner_with = |color: Color| {
        let mut interner = HighlightStyleInterner::default();
        interner.push(HighlightStyle {
            foreground: Some(color),
            ..Default::default()
        });
        Arc::new(interner)
    };

    let mut display_map = create_display_map("let x = 1\n");
    let style_id = {
        let mut probe = HighlightStyleInterner::default();
        probe.push(HighlightStyle::default())
    };
    let token = {
        let snap = display_map.multi_buffer.snapshot();
        SemanticTokenHighlight {
            range: snap.anchor_at(0, stoat_text::Bias::Right)
                ..snap.anchor_at(3, stoat_text::Bias::Left),
            style: style_id,
        }
    };
    let install = |display_map: &mut DisplayMap, color: Color| {
        display_map.set_semantic_token_highlights(
            BufferId::new(0),
            Arc::from(vec![token.clone()]),
            interner_with(color),
        );
    };

    let mut cache = None;
    let painted = |display_map: &mut DisplayMap, cache: &mut Option<_>| {
        let snapshot = display_map.snapshot();
        snapshot
            .highlighted_chunks_cached(0..1, cache)
            .filter_map(|chunk| chunk.highlight_style?.foreground)
            .collect::<Vec<_>>()
    };

    install(&mut display_map, Color::Red);
    assert_eq!(painted(&mut display_map, &mut cache), vec![Color::Red]);

    // Drops the cached snapshot and moves no version, which is what leaves
    // the install below holding the only reference to the channel map.
    display_map.insert_blocks(Vec::new());
    install(&mut display_map, Color::Blue);

    assert_eq!(
        painted(&mut display_map, &mut cache),
        vec![Color::Blue],
        "the install is newer than the cached endpoints however the Arc behaved"
    );
}

#[test]
fn clearing_an_absent_highlight_key_leaves_the_map_alone() {
    use super::highlights::{HighlightKey, HighlightLayer, HighlightStyle};
    use stoat_text::Bias;

    let mut display_map = create_display_map("fn alpha() {}\n");
    let present = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    let absent = HighlightKey::layer(HighlightLayer::DocumentHighlightWrite);

    let range = {
        let snap = display_map.multi_buffer.snapshot();
        snap.anchor_at(3, Bias::Right)..snap.anchor_at(8, Bias::Left)
    };
    display_map.highlight_text(present, vec![range], HighlightStyle::default());

    // A live snapshot is what puts the map's refcount above one, which is
    // the condition under which a mutable borrow would deep-clone it.
    let _snapshot = display_map.snapshot();
    display_map.highlights_dirty = false;
    let before = display_map.text_highlights.clone();

    assert!(
        !display_map.clear_highlights(absent),
        "nothing was stored under the absent key",
    );
    assert!(
        Arc::ptr_eq(&before, &display_map.text_highlights),
        "clearing an absent key must not rebuild the map",
    );
    assert!(
        !display_map.highlights_dirty,
        "a clear that removed nothing leaves the highlights clean",
    );

    assert!(
        display_map.clear_highlights(present),
        "the stored key still clears",
    );
    assert!(display_map.highlights_dirty, "a real clear marks dirty");
}

/// A keystroke takes six to eight snapshots, and each one used to walk and
/// reallocate the whole nested inlay-highlight map. Sharing it makes a
/// snapshot a refcount bump, and a highlight change still takes its own
/// copy so no snapshot already handed out sees the mutation.
#[test]
fn snapshots_share_the_inlay_highlight_map_until_it_changes() {
    use super::highlights::{HighlightKey, HighlightLayer, HighlightStyle, InlayHighlight};
    use stoat_text::Bias;

    let mut display_map = create_display_map("fn alpha() {}\n");
    let anchor = display_map
        .multi_buffer
        .snapshot()
        .anchor_at(3, Bias::Right);
    let ids = display_map.splice_inlays(
        Vec::new(),
        vec![(anchor, ": u32".to_string(), InlayKind::Hint)],
    );
    let inlay = *ids.first().expect("the splice added an inlay");

    let key = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    display_map.highlight_inlays(
        key,
        vec![InlayHighlight { inlay, range: 0..5 }],
        HighlightStyle::default(),
    );

    let first = display_map.snapshot();
    assert_eq!(first.inlay_highlights().len(), 1, "the fixture stored one");
    assert!(
        Arc::ptr_eq(
            first.inlay_highlights(),
            display_map.snapshot().inlay_highlights()
        ),
        "a snapshot served from the cache shares the map rather than copying it",
    );

    // Splicing an inlay invalidates the cache without touching a highlight,
    // so the rebuild has to carry the same map forward rather than mint one.
    display_map.splice_inlays(
        Vec::new(),
        vec![(anchor, ": u8".to_string(), InlayKind::Hint)],
    );
    assert!(
        Arc::ptr_eq(
            first.inlay_highlights(),
            display_map.snapshot().inlay_highlights()
        ),
        "a rebuild that changed no highlight shares the map too",
    );

    assert!(display_map.clear_highlights(key), "the key was stored");
    let third = display_map.snapshot();
    assert!(
        !Arc::ptr_eq(first.inlay_highlights(), third.inlay_highlights()),
        "a highlight change copies rather than mutating a shared map",
    );
    assert_eq!(
        first.inlay_highlights().len(),
        1,
        "so a snapshot taken before the clear still sees the highlight",
    );
    assert!(
        third.inlay_highlights().is_empty(),
        "and one taken after sees it gone",
    );
}

#[test]
fn highlight_text_orders_ranges_by_resolved_start() {
    use super::highlights::{HighlightKey, HighlightLayer, HighlightStyle};
    use stoat_text::{Anchor, Bias};

    let shared = Arc::new(RwLock::new(TextBuffer::with_text(
        BufferId::new(0),
        "aaa\nbbb\nccc\nddd\n",
    )));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );

    let ranges: Vec<Range<Anchor>> = {
        let snap = display_map.multi_buffer.snapshot();
        [(12usize, 15usize), (0, 3), (8, 11), (4, 7)]
            .iter()
            .map(|&(start, end)| {
                snap.anchor_at(start, Bias::Right)..snap.anchor_at(end, Bias::Left)
            })
            .collect()
    };

    // Edited after the anchors were minted, so their stored offsets are no
    // longer where they resolve and the sort has to ask the buffer.
    {
        let mut buf = shared.write().expect("poisoned");
        buf.edit(0..0, "// header\n");
    }

    let key = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    display_map.highlight_text(key, ranges, HighlightStyle::default());

    let snapshot = display_map.multi_buffer.snapshot();
    let stored = display_map
        .text_highlights
        .get(&key)
        .expect("the ranges are stored under their key");
    let starts: Vec<usize> = stored
        .1
        .iter()
        .map(|range| snapshot.resolve_anchor(&range.start))
        .collect();

    assert_eq!(
        starts,
        vec![10, 14, 18, 22],
        "ranges are stored ascending by resolved start, whatever order they arrived in",
    );
}

/// Painting row by row through a carried replay renders each row exactly as
/// opening that row's stream on its own does.
///
/// The replay is only a shortcut past work the per-row stream would repeat,
/// so any divergence is a colouring bug, and one that paints plausible text
/// rather than failing. Tokens overlap across rows so a row's opening styles
/// genuinely depend on what the rows above it left active, and the check
/// runs wrapped as well as unwrapped because the two take different paths
/// through the wrap layer.
#[test]
fn row_by_row_painting_matches_opening_each_row_alone() {
    use super::highlights::{HighlightStyle, HighlightStyleInterner, SemanticTokenHighlight};
    use ratatui::style::Color;
    use stoat_text::Bias;

    let text = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\nfn delta() {}\nfn epsilon() {}\n";
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text)));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );

    let (tokens, interner) = {
        let snap = display_map.multi_buffer.snapshot();
        let mut interner = HighlightStyleInterner::default();
        let colors = [Color::Red, Color::Green, Color::Blue].map(|color| {
            interner.push(HighlightStyle {
                foreground: Some(color),
                ..Default::default()
            })
        });
        // Spans deliberately straddle row boundaries, and start and end at
        // offsets that are not multiples of any wrap width tried below, so
        // some boundaries fall part-way through a continuation row. A row
        // opened cold and one opened from the replay agree there only if the
        // replay is right.
        let tokens: Arc<[SemanticTokenHighlight]> = [(3usize, 57usize), (11, 37), (23, 62)]
            .iter()
            .zip(colors)
            .map(|(&(start, end), style)| SemanticTokenHighlight {
                range: snap.anchor_at(start, Bias::Right)..snap.anchor_at(end, Bias::Left),
                style,
            })
            .collect();
        (tokens, Arc::new(interner))
    };
    display_map.set_semantic_token_highlights(BufferId::new(0), tokens, interner);

    for wrap_width in [None, Some(5u32), Some(8u32), Some(11u32)] {
        display_map.set_wrap_width(wrap_width);
        let snapshot = display_map.snapshot();
        let rows = 0..snapshot.line_count();
        let endpoints = snapshot.highlighted_endpoints(rows.clone());

        let styled = |chunks: super::BlockChunks<'_>| {
            chunks
                .map(|c| (c.text.into_owned(), c.highlight_style))
                .collect::<Vec<_>>()
        };
        let mut cursor = snapshot.row_highlight_cursor(endpoints.clone());
        for row in rows {
            assert_eq!(
                styled(snapshot.row_chunks(row, &mut cursor)),
                styled(snapshot.highlighted_chunks_with_endpoints(row..row + 1, endpoints.clone())),
                "row {row} diverged at wrap width {wrap_width:?}",
            );
        }
    }
}

#[test]
fn installing_tokens_indexes_them_like_a_per_anchor_build() {
    use super::highlights::{
        BufferSemanticTokens, HighlightStyle, HighlightStyleInterner, SemanticTokenHighlight,
    };
    use stoat_text::{Anchor, Bias};

    let shared = Arc::new(RwLock::new(TextBuffer::with_text(
        BufferId::new(0),
        "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n",
    )));
    let mut display_map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );

    let (tokens, interner) = {
        let snap = display_map.multi_buffer.snapshot();
        let mut interner = HighlightStyleInterner::default();
        let style = interner.push(HighlightStyle::default());
        // An enclosing token ahead of the three it contains, the order
        // captures() emits an outer node and its children in. Without one
        // the ends rise monotonically, the running argmax is the identity,
        // and the index cannot distinguish a correct build from a wrong one.
        let tokens: Arc<[SemanticTokenHighlight]> = [(0usize, 40usize), (3, 8), (17, 21), (30, 35)]
            .iter()
            .map(|&(start, end)| SemanticTokenHighlight {
                range: snap.anchor_at(start, Bias::Right)..snap.anchor_at(end, Bias::Left),
                style,
            })
            .collect();
        (tokens, Arc::new(interner))
    };

    // Fragment the buffer first. On an untouched one every anchor still
    // resolves to the offset it was minted from, so any way of building the
    // index agrees and the comparison below proves nothing.
    {
        let mut buf = shared.write().expect("poisoned");
        buf.edit(0..0, "// header\n");
        buf.edit(20..20, "  ");
    }

    display_map.set_semantic_token_highlights(BufferId::new(0), tokens.clone(), interner.clone());

    let snapshot = display_map.multi_buffer.snapshot();
    let resolve = |a: &Anchor| snapshot.resolve_anchor(a);
    let per_anchor = BufferSemanticTokens::new(tokens, interner, resolve);
    let installed = display_map
        .semantic_token_highlights
        .get(&BufferId::new(0))
        .expect("the channel is installed under its buffer id");

    let len = snapshot.rope().len();
    for start in 0..=len {
        for end in [start, start + 1, len] {
            let end = end.min(len);
            assert_eq!(
                installed.overlap_bounds(&(start..end), resolve),
                per_anchor.overlap_bounds(&(start..end), resolve),
                "bounds must agree for {start}..{end}",
            );
        }
    }
}

/// Every row an incrementally-synced map renders matches a map built from
/// scratch over the same text, folds, blocks, inlays and wrap width.
///
/// Each layer hands the next a row patch saying which rows changed and how
/// many replaced them. A patch that misreports either sends every layer
/// above it building a tree over rows that moved, and the result is a
/// rendered row in the wrong place rather than a crash or a bad count. The
/// other randomized display-map tests read carried fold offsets and fold
/// records, never a transform tree or a rendered row, so nothing else here
/// compares what the reader actually sees against what it should be.
///
/// Folds and blocks are read back off the incremental map to re-apply them,
/// which is the only way to name where they ended up. That makes this a
/// check that the rows rendered for a given fold and block set are right,
/// not that the positions were carried right. Carrying is covered by
/// `carried_fold_offsets_match_a_full_resolve` and
/// `blocks_follow_the_row_they_mark_across_an_edit`.
///
/// Blocks come from the map's carried list rather than from a rendered row,
/// because the tree holds each block as it was inserted. Reading a
/// placement off a snapshot names the row the block went in at, which
/// re-applies it to the wrong row once an edit has moved it.
#[test]
fn incremental_sync_matches_a_fresh_build_over_random_edits() {
    use super::Block;
    use stoat_text::{Anchor, Bias};

    // The same generator and seed derivation the fold-carrying test uses,
    // so a seed names the same thing in both.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    // Tabs make the tab layer expand, the wide characters make it and the
    // wrap layer disagree about columns, and the combining mark rides on a
    // base character rather than standing alone. Plain rows in between keep
    // the ordinary path represented.
    let text: String = (0..30)
        .map(|i| match i % 4 {
            0 => format!("line{i}\twith a tab\n"),
            1 => format!("line{i} \u{5e7f}\u{4e1c}\u{8bdd} wide\n"),
            2 => format!("line{i} e\u{301}accented\n"),
            _ => format!("line{i} plain words here\n"),
        })
        .collect();

    for seed in 0..40u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);

        let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), &text)));
        let multi = MultiBuffer::singleton(shared.clone());
        let mut map = DisplayMap::new(multi, test_executor(), crate::test_notify());

        let wrap_width = match lcg(&mut state) % 3 {
            0 => None,
            _ => Some(5 + (lcg(&mut state) % 25) as u32),
        };
        map.set_wrap_width(wrap_width);

        // Disjoint and ordered, so the fold merge pass does not rewrite them
        // out from under the read-back below.
        let mut fold_ranges = Vec::new();
        let mut row = 0u32;
        while row < 26 && fold_ranges.len() < 3 {
            if lcg(&mut state).is_multiple_of(2) {
                let span = 1 + (lcg(&mut state) % 3) as u32;
                fold_ranges.push(Point::new(row, 0)..Point::new(row + span, 0));
                row += span;
            }
            row += 1 + (lcg(&mut state) % 3) as u32;
        }
        if !fold_ranges.is_empty() {
            map.fold(fold_ranges);
        }

        let blocks: Vec<BlockProperties> = (0..lcg(&mut state) % 4)
            .map(|i| {
                let row = (lcg(&mut state) % 28) as u32;
                let placement = match lcg(&mut state) % 3 {
                    0 => BlockPlacement::Above(row),
                    1 => BlockPlacement::Below(row),
                    _ => BlockPlacement::Replace {
                        start: row,
                        end: row + 1 + (lcg(&mut state) % 2) as u32,
                    },
                };
                BlockProperties::from_text(placement, vec![format!("block{i}")], BlockStyle::Fixed)
            })
            .collect();
        if !blocks.is_empty() {
            map.insert_blocks(blocks);
        }

        // Anchored at row starts, so an inlay never lands inside a wide
        // character. The anchors themselves are handed to both maps, since
        // they survive the edits below and resolve to the same final spots.
        let inlays: Vec<(Anchor, String, InlayKind)> = {
            let snap = map.multi_buffer.snapshot();
            (0..lcg(&mut state) % 3)
                .map(|i| {
                    let row = (lcg(&mut state) % 29) as u32;
                    let offset = snap.rope().point_to_offset(Point::new(row, 0));
                    (
                        snap.anchor_at(offset, Bias::Left),
                        format!(": hint{i}"),
                        InlayKind::Hint,
                    )
                })
                .collect()
        };
        if !inlays.is_empty() {
            map.splice_inlays(Vec::new(), inlays.clone());
        }

        for round in 0..4 {
            for _ in 0..1 + lcg(&mut state) % 3 {
                let len = shared.read().expect("poisoned").rope().len();
                let at = (lcg(&mut state) as usize) % (len + 1);

                // Both endpoints snap to grapheme boundaries. An edit
                // splitting one of the wide characters panics in the rope.
                let clip = |off: usize| {
                    shared
                        .read()
                        .expect("poisoned")
                        .rope()
                        .clip_to_grapheme_boundary(off.min(len), Bias::Left)
                };
                match lcg(&mut state) % 3 {
                    0 => {
                        let (start, end) = (clip(at), clip(at + 4));
                        shared.write().expect("poisoned").edit(start..end, "");
                    },
                    // A same-size replace moves no offset and changes no
                    // row count, which is the shape that defeats the
                    // version and touch mechanisms the layers carry state
                    // with.
                    1 => {
                        let (start, end) = (clip(at), clip(at + 2));
                        let width = end - start;
                        if width > 0 {
                            let filler = "q".repeat(width);
                            shared.write().expect("poisoned").edit(start..end, &filler);
                        }
                    },
                    _ => {
                        let start = clip(at);
                        shared.write().expect("poisoned").edit(start..start, "zz\n");
                    },
                }
            }

            let rows = {
                let snapshot = map.snapshot();
                (0..snapshot.line_count())
                    .map(|row| {
                        let kind = match snapshot.classify_row(row) {
                            BlockRowKind::BufferRow { buffer_row } => {
                                format!("buf{buffer_row}")
                            },
                            BlockRowKind::Block { block, line_index } => block.get_line(line_index),
                        };
                        (kind, snapshot.display_line(row))
                    })
                    .collect::<Vec<_>>()
            };

            // The folds and blocks as they now stand, which is the only
            // way to name where the edits left them.
            let carried_folds: Vec<Range<Point>> = {
                let snapshot = map.snapshot();
                let fold_snapshot = snapshot.fold_snapshot();
                let inlay_snapshot = snapshot.inlay_snapshot();
                fold_snapshot
                    .folds_in_range(InlayPoint::new(0, 0)..InlayPoint::new(u32::MAX, 0))
                    .into_iter()
                    .map(|fold| {
                        inlay_snapshot.to_buffer_point(fold.range.start)
                            ..inlay_snapshot.to_buffer_point(fold.range.end)
                    })
                    .collect()
            };
            // Read off the map's own carried list, not off a snapshot. The
            // transform tree holds each block as it was inserted, so a
            // placement taken from a rendered row names the row the block
            // went in at rather than the row it now occupies.
            //
            // Re-applied in id order, which is insertion order, rather than
            // the row order the list is kept in. Two blocks a fold collapses
            // onto one row are separated by priority and then by id, so a
            // fresh map only renders them the same way round if it mints
            // its ids in the same order.
            let carried_blocks: Vec<BlockProperties> = {
                let mut blocks: Vec<&Block> = map.block_map.custom_blocks.iter().collect();
                blocks.sort_by_key(|block| block.0.id);
                blocks
                    .into_iter()
                    .map(|block| {
                        let label = block.get_line(0);
                        let mut props = BlockProperties::from_text(
                            block.0.placement,
                            vec![label],
                            BlockStyle::Fixed,
                        );
                        props.priority = block.0.priority;
                        props
                    })
                    .collect()
            };

            let fresh_rows = {
                let multi = MultiBuffer::singleton(shared.clone());
                let mut fresh = DisplayMap::new(multi, test_executor(), crate::test_notify());
                fresh.set_wrap_width(wrap_width);
                if !carried_folds.is_empty() {
                    fresh.fold(carried_folds);
                }
                if !carried_blocks.is_empty() {
                    fresh.insert_blocks(carried_blocks);
                }
                if !inlays.is_empty() {
                    fresh.splice_inlays(Vec::new(), inlays.clone());
                }

                let snapshot = fresh.snapshot();
                (0..snapshot.line_count())
                    .map(|row| {
                        let kind = match snapshot.classify_row(row) {
                            BlockRowKind::BufferRow { buffer_row } => {
                                format!("buf{buffer_row}")
                            },
                            BlockRowKind::Block { block, line_index } => block.get_line(line_index),
                        };
                        (kind, snapshot.display_line(row))
                    })
                    .collect::<Vec<_>>()
            };

            assert_eq!(
                rows.len(),
                fresh_rows.len(),
                "seed {seed} round {round}: row count",
            );
            for (row, (incremental, fresh)) in rows.iter().zip(&fresh_rows).enumerate() {
                assert_eq!(incremental, fresh, "seed {seed} round {round} row {row}",);
            }
        }
    }
}

/// The stack end to end, over generated buffers, hints, folds, wrap widths
/// and block sets.
///
/// Each layer's own suite holds it against the layer below. Nothing holds
/// the composition against the buffer, which is where an error every layer
/// reports consistently to its neighbour compounds into a display position
/// naming the wrong text.
///
/// The round trip is stated from the buffer side, because going the other
/// way and requiring the display point back is too strong under soft wrap.
/// The end of a wrapped row and the start of its continuation are one
/// buffer position, both are positions a caret can occupy, and
/// [`DisplaySnapshot::buffer_to_display`] has to pick one of them.
///
/// The round trip is skipped for a document whose every row a `Replace`
/// block swallowed. There is no buffer position to answer with there, so
/// requiring one would assert something false.
#[test]
fn the_display_stack_round_trips_and_measures_what_it_paints() {
    use stoat_text::Bias;
    for seed in 0..256 {
        let mut display_map = sampler::random_display_map(seed);
        let snapshot = display_map.snapshot();
        let addressable = (0..snapshot.line_count())
            .any(|row| matches!(snapshot.classify_row(row), BlockRowKind::BufferRow { .. }));

        for row in 0..snapshot.line_count() {
            for column in 0..=snapshot.line_len(row) + 1 {
                for bias in [Bias::Left, Bias::Right] {
                    let clipped = snapshot.clip_point(DisplayPoint::new(row, column), bias);
                    assert_eq!(
                        snapshot.clip_point(clipped, bias),
                        clipped,
                        "seed {seed}: {row}:{column} clipped {bias:?} moves again",
                    );

                    if !addressable {
                        continue;
                    }
                    let buffer = snapshot.display_to_buffer(clipped).unwrap_or_else(|| {
                        panic!("seed {seed}: {row}:{column} {bias:?} clips off the buffer")
                    });
                    // A `Replace` block can hide the row a buffer position
                    // is shown on, and then it has no display position to
                    // read back from. That is the block layer's contract,
                    // not a mismatch.
                    let shown = snapshot.buffer_to_display(buffer);
                    let Some(back) = snapshot.display_to_buffer(shown) else {
                        continue;
                    };
                    assert_eq!(
                        back, buffer,
                        "seed {seed}: {row}:{column} {bias:?} names {buffer:?}, which does \
                             not survive being shown and read back",
                    );
                }
            }
        }

        // Ascending buffer points give non-descending display points. Not
        // strictly ascending, since a fold collapses a whole range onto the
        // one position that stands for it.
        let rope = snapshot.buffer_snapshot().rope();
        let mut previous: Option<(Point, DisplayPoint)> = None;
        for row in 0..=rope.max_point().row {
            for column in 0..=rope.line_len(row) {
                let point = Point::new(row, column);
                if rope.clip_point(point, Bias::Left) != point {
                    continue;
                }

                let display = snapshot.buffer_to_display(point);
                if let Some((last_point, last_display)) = previous {
                    assert!(
                        display >= last_display,
                        "seed {seed}: {last_point:?} shows at {last_display:?} but the later \
                             {point:?} shows at {display:?}",
                    );
                }
                previous = Some((point, display));
            }
        }

        for row in 0..snapshot.line_count() {
            let painted: u32 = snapshot
                .highlighted_chunks(row..row + 1)
                .map(|chunk| {
                    chunk
                        .text
                        .chars()
                        .filter(|&ch| ch != '\n')
                        .map(display_width)
                        .sum::<u32>()
                })
                .sum();
            assert_eq!(
                snapshot.line_len(row),
                painted,
                "seed {seed}: row {row} measures a width it does not paint",
            );
        }
    }
}

/// Wrapping only ever splits a row into more rows, so a wrap snapshot can
/// never show fewer than the fold layer it holds.
///
/// Two halves of one snapshot disagreeing is invisible where it happens and
/// surfaces far away, as a coordinate resolving past the end of a document
/// that is not actually that short.
#[test]
fn a_wrap_snapshot_shows_at_least_the_rows_beneath_it() {
    for seed in 0..256 {
        let mut display_map = sampler::random_display_map(seed);
        let wrap = display_map.sync_through_wrap().snapshot;
        let fold_rows = wrap.tab_snapshot().fold_snapshot().line_count();

        assert!(
            wrap.line_count() >= fold_rows,
            "seed {seed}: wrap shows {} rows over a fold layer of {fold_rows}, at width {:?}",
            wrap.line_count(),
            wrap.wrap_width(),
        );
    }
}

/// A step counts the rows that hold text, so it passes over the rows of a
/// block, takes each row of a wrapped line, and stops at the first and the
/// last of them.
///
/// A `Replace` block hides rows of text, which leaves a step no row to land
/// on, so only the documents without one take part.
#[test]
fn a_step_counts_the_rows_that_hold_text() {
    let mut blocks_crossed = 0;
    for seed in 0..256 {
        let snapshot = sampler::random_display_map(seed).snapshot();
        let rows: Vec<u32> = (0..snapshot.line_count())
            .filter(|&row| matches!(snapshot.classify_row(row), BlockRowKind::BufferRow { .. }))
            .collect();
        if rows.len() as u32 != snapshot.wrap_snapshot().line_count() {
            continue;
        }
        blocks_crossed += snapshot.line_count() - rows.len() as u32;

        let count = rows.len() as i64;
        for (at, &row) in rows.iter().enumerate() {
            let reached: Vec<u32> = (-count..=count)
                .map(|steps| snapshot.text_row_past(row, steps))
                .collect();
            let expected: Vec<u32> = (-count..=count)
                .map(|steps| rows[(at as i64 + steps).clamp(0, count - 1) as usize])
                .collect();
            assert_eq!(reached, expected, "seed {seed}: steps from row {row}");
        }
    }
    assert!(blocks_crossed > 100, "the sweep should cross blocks");
}

/// Seven rows of one short word each.
const SEVEN: &str = "zero\none\ntwo\nthree\nfour\nfive\nsix";

/// A map over [`SEVEN`] showing each run of rows, end exclusive, in list
/// order.
fn showing(runs: &[(u32, u32)]) -> (Arc<RwLock<TextBuffer>>, DisplayMap) {
    showing_labeled(&unlabeled(runs), None)
}

/// A map over [`SEVEN`] showing each run of rows, end exclusive, in list
/// order, with the label drawn above it and `tail` under the last.
///
/// The map holds a snapshot taken before the ranges, so a setter that left
/// the cache in place would go on showing the whole buffer.
fn showing_labeled(
    runs: &[(u32, u32, Option<&str>)],
    tail: Option<&str>,
) -> (Arc<RwLock<TextBuffer>>, DisplayMap) {
    let shared = Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), SEVEN)));
    let mut map = DisplayMap::new(
        MultiBuffer::singleton(shared.clone()),
        test_executor(),
        crate::test_notify(),
    );
    map.snapshot();
    show_labeled(&mut map, runs, tail);
    (shared, map)
}

/// Show each run of rows of `map`, end exclusive, in list order.
fn show(map: &mut DisplayMap, runs: &[(u32, u32)]) {
    show_labeled(map, &unlabeled(runs), None);
}

/// Show each run of rows of `map`, end exclusive, in list order, with the
/// label drawn above it and `tail` under the last.
fn show_labeled(map: &mut DisplayMap, runs: &[(u32, u32, Option<&str>)], tail: Option<&str>) {
    let ranges = {
        let whole = map.buffer_snapshot();
        let row_start = |row| whole.rope().point_to_offset(Point::new(row, 0));
        runs.iter()
            .map(|&(first, end, label)| ShownRange {
                range: row_start(first)..row_start(end),
                label_above: label.map(Arc::from),
            })
            .collect()
    };
    map.set_shown_ranges(ranges, tail.map(Arc::from));
}

fn unlabeled(runs: &[(u32, u32)]) -> Vec<(u32, u32, Option<&'static str>)> {
    runs.iter()
        .map(|&(first, end)| (first, end, None))
        .collect()
}

/// Each display row as the real row it shows, or as the label of the hidden
/// run it stands for.
fn labeled_rows(map: &mut DisplayMap) -> Vec<(Option<u32>, Option<String>)> {
    let snapshot = map.snapshot();
    (0..snapshot.line_count())
        .map(|row| {
            let real = match snapshot.classify_row(row) {
                BlockRowKind::BufferRow { buffer_row } => Some(buffer_row),
                BlockRowKind::Block { .. } => None,
            };
            (real, snapshot.hidden_run_label(row).map(str::to_string))
        })
        .collect()
}

/// A row of text in [`labeled_rows`].
fn text_row(real: u32) -> (Option<u32>, Option<String>) {
    (Some(real), None)
}

/// A hidden-run row in [`labeled_rows`].
fn run_row(label: &str) -> (Option<u32>, Option<String>) {
    (None, Some(label.to_string()))
}

/// Every display row's text as the chunk stream paints it, rows joined by
/// `\n`.
fn chunk_text(map: &mut DisplayMap) -> String {
    let snapshot = map.snapshot();
    snapshot
        .highlighted_chunks(0..snapshot.line_count())
        .map(|chunk| chunk.text)
        .collect()
}

/// The real row each display row shows, `None` for a row a block draws.
fn buffer_rows(snapshot: &DisplaySnapshot) -> Vec<Option<u32>> {
    (0..snapshot.line_count())
        .map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { buffer_row } => Some(buffer_row),
            BlockRowKind::Block { .. } => None,
        })
        .collect()
}

/// Byte ranges as start and end pairs, so a list of one can be written out.
fn spans(ranges: Vec<Range<usize>>) -> Vec<(usize, usize)> {
    ranges
        .into_iter()
        .map(|range| (range.start, range.end))
        .collect()
}

fn hint_at(map: &DisplayMap, offset: usize, text: &str) -> (stoat_text::Anchor, String, InlayKind) {
    let whole = map.buffer_snapshot();
    (
        whole.anchor_at(offset, stoat_text::Bias::Left),
        text.to_string(),
        InlayKind::Hint,
    )
}

#[test]
fn display_rows_follow_the_shown_order() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    assert_eq!(
        (chunk_text(&mut map), map.snapshot().shows_ranges()),
        ("four\nfive\nzero\none".to_string(), true)
    );
}

#[test]
fn display_to_buffer_answers_real_rows_under_reorder() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let snapshot = map.snapshot();

    assert_eq!(
        (0..4)
            .map(|row| snapshot.display_to_buffer(DisplayPoint::new(row, 1)))
            .collect::<Vec<_>>(),
        [4, 5, 0, 1].map(|row| Some(Point::new(row, 1)))
    );
    assert_eq!(
        [
            snapshot.row_start_at_or_after(2),
            Some(snapshot.wrap_to_buffer(WrapPoint::new(1, 2))),
        ],
        [Some(Point::new(0, 0)), Some(Point::new(5, 2))]
    );
}

#[test]
fn buffer_to_display_of_a_hidden_point_is_the_next_shown_range() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let snapshot = map.snapshot();
    let display = |row, column| snapshot.buffer_to_display(Point::new(row, column));

    assert_eq!(
        [display(2, 1), display(6, 2), display(5, 2), display(1, 3)],
        [
            DisplayPoint::new(0, 0),
            DisplayPoint::new(1, 4),
            DisplayPoint::new(1, 2),
            DisplayPoint::new(3, 3),
        ],
        "two goes to the start of four, six back to the end of five"
    );
    assert_eq!(
        snapshot.buffer_to_tab_point(Point::new(1, 2)),
        TabPoint::new(3, 2)
    );
}

#[test]
fn classify_row_reports_real_rows() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    assert_eq!(
        buffer_rows(&map.snapshot()),
        [Some(4), Some(5), Some(0), Some(1)]
    );
}

#[test]
fn a_labeled_range_gets_one_row_above_it() {
    let (_, mut map) = showing_labeled(&[(4, 6, None), (0, 2, Some("zero, one"))], None);
    assert_eq!(
        labeled_rows(&mut map),
        [
            text_row(4),
            text_row(5),
            run_row("zero, one"),
            text_row(0),
            text_row(1),
        ]
    );
}

#[test]
fn an_unlabeled_range_gets_no_row() {
    let (_, mut map) = showing_labeled(&[(4, 6, Some("four, five")), (0, 2, None)], None);
    assert_eq!(
        labeled_rows(&mut map),
        [
            run_row("four, five"),
            text_row(4),
            text_row(5),
            text_row(0),
            text_row(1),
        ]
    );
}

#[test]
fn the_tail_label_row_stands_under_the_last_range() {
    let (_, mut map) = showing_labeled(&[(4, 6, None), (0, 2, None)], Some("the rest"));
    assert_eq!(
        labeled_rows(&mut map),
        [
            text_row(4),
            text_row(5),
            text_row(0),
            text_row(1),
            run_row("the rest"),
        ]
    );
}

#[test]
fn hidden_run_rows_follow_an_edit_above_them() {
    let (shared, mut map) = showing_labeled(&[(0, 2, None), (4, 6, Some("four"))], Some("end"));
    let before = labeled_rows(&mut map);

    shared.write().expect("poisoned").edit(2..2, "\n");

    assert_eq!(
        [before, labeled_rows(&mut map)],
        [
            vec![
                text_row(0),
                text_row(1),
                run_row("four"),
                text_row(4),
                text_row(5),
                run_row("end"),
            ],
            vec![
                text_row(0),
                text_row(1),
                text_row(2),
                run_row("four"),
                text_row(5),
                text_row(6),
                run_row("end"),
            ],
        ],
        "a row opened in the first range pushes both label rows down one"
    );
}

#[test]
fn clearing_ranges_removes_their_hidden_run_rows() {
    let (_, mut map) = showing_labeled(&[(4, 6, Some("four"))], Some("end"));
    map.clear_shown_ranges();
    assert_eq!(
        labeled_rows(&mut map),
        (0..7).map(text_row).collect::<Vec<_>>()
    );
}

#[test]
fn buffer_text_stays_whole_under_ranges() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let snapshot = map.snapshot();

    assert_eq!(
        (
            snapshot.text(),
            snapshot.buffer_line_count(),
            snapshot.lines().collect::<Vec<_>>(),
        ),
        (SEVEN, 7, SEVEN.split('\n').collect::<Vec<_>>())
    );
    assert_eq!(
        [
            snapshot
                .buffer_chars_at(Point::new(2, 1))
                .map(|(c, _)| c)
                .take(4)
                .collect::<String>(),
            snapshot
                .reverse_buffer_chars_at(Point::new(3, 0))
                .map(|(c, _)| c)
                .take(4)
                .collect(),
        ],
        ["wo\nt", "\nowt"]
    );
    assert_eq!(
        (
            snapshot.visual_column(Point::new(5, 3)),
            snapshot.buffer_column_at_visual(6, 2, stoat_text::Bias::Left),
        ),
        (3, 2),
        "columns are read on the real row"
    );
}

#[test]
fn clearing_ranges_restores_the_singleton_rows() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    map.snapshot();
    let set = map.shows_ranges();
    map.clear_shown_ranges();
    let snapshot = map.snapshot();

    assert_eq!(
        (
            chunk_text(&mut map),
            buffer_rows(&snapshot),
            [set, map.shows_ranges(), snapshot.shows_ranges()],
        ),
        (
            SEVEN.to_string(),
            (0..7).map(Some).collect(),
            [true, false, false]
        )
    );
}

#[test]
fn an_edit_inside_a_shown_range_shows_in_place() {
    let (shared, mut map) = showing(&[(4, 6), (0, 2)]);
    let mut after = |range: Range<usize>, text: &str| {
        shared.write().expect("poisoned").edit(range, text);
        chunk_text(&mut map)
    };

    assert_eq!(
        [after(19..19, "X"), after(10..11, "W"), after(0..0, "Y")],
        [
            "Xfour\nfive\nzero\none",
            "Xfour\nfive\nzero\none",
            "Xfour\nfive\nYzero\none",
        ],
        "the edit to hidden row two shows nothing"
    );
}

#[test]
fn a_fold_reaching_a_hidden_run_renders_nothing() {
    let (_, mut map) = showing(&[(0, 2), (4, 6)]);
    map.fold(vec![
        Point::new(1, 1)..Point::new(2, 2),
        Point::new(4, 1)..Point::new(4, 3),
    ]);
    let snapshot = map.snapshot();

    assert_eq!(
        chunk_text(&mut map),
        "zero\none\nf...r\nfive",
        "only the fold inside one range renders"
    );
    assert_eq!(
        (0..7)
            .map(|row| snapshot.is_line_folded(row))
            .collect::<Vec<_>>(),
        [false, false, false, false, true, false, false]
    );
}

#[test]
fn an_inlay_on_a_hidden_line_draws_nothing() {
    let (_, mut map) = showing(&[(0, 2), (4, 6)]);
    let hints = vec![hint_at(&map, 12, ": u32"), hint_at(&map, 23, ": u32")];
    map.splice_inlays(Vec::new(), hints);
    let shown = chunk_text(&mut map);
    map.clear_shown_ranges();

    assert_eq!(
        [shown, chunk_text(&mut map)],
        [
            "zero\none\nfour: u32\nfive",
            "zero\none\ntwo: u32\nthree\nfour: u32\nfive\nsix",
        ],
        "the hint on hidden row two draws once the row shows"
    );
}

#[test]
fn inlays_draw_in_place_whatever_order_the_ranges_show() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let first = vec![hint_at(&map, 4, "!")];
    map.splice_inlays(Vec::new(), first);
    let second = vec![hint_at(&map, 23, "?")];
    map.splice_inlays(Vec::new(), second);
    let spliced = chunk_text(&mut map);
    show(&mut map, &[(0, 2), (4, 6)]);

    assert_eq!(
        [spliced, chunk_text(&mut map)],
        ["four?\nfive\nzero!\none", "zero!\none\nfour?\nfive"],
        "spliced into one order, then shown in the other"
    );
}

/// Over one row, where a change of ranges moves no row, so the ranges alone
/// must take the blocks down.
#[test]
fn deleted_line_blocks_are_absent_under_ranges() {
    let diff = make_diff_with_deletion(0, "line1\ndeleted", 6..13, 1);
    let mut map = create_display_map_with_diff("line1", diff);
    let before = buffer_rows(&map.snapshot());
    map.set_shown_ranges(
        vec![ShownRange {
            range: 0..5,
            label_above: None,
        }],
        None,
    );
    let under = buffer_rows(&map.snapshot());
    map.clear_shown_ranges();

    assert_eq!(
        [before, under, buffer_rows(&map.snapshot())],
        [vec![Some(0), None], vec![Some(0)], vec![Some(0), None]]
    );
}

#[test]
fn custom_blocks_fall_to_the_first_row_when_shown_ranges_change() {
    let mut map = create_display_map(SEVEN);
    map.insert_blocks(vec![BlockProperties::from_text(
        BlockPlacement::Below(1),
        vec!["note".to_string()],
        BlockStyle::Fixed,
    )]);
    let before = buffer_rows(&map.snapshot());
    show(&mut map, &[(4, 6), (0, 2)]);
    let under = buffer_rows(&map.snapshot());
    map.clear_shown_ranges();

    assert_eq!(
        [before, under, buffer_rows(&map.snapshot())],
        [
            vec![
                Some(0),
                Some(1),
                None,
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6)
            ],
            vec![Some(4), None, Some(5), Some(0), Some(1)],
            vec![
                Some(0),
                None,
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6)
            ],
        ],
        "each change replaces every row the block could mark"
    );
}

#[test]
fn layer_row_answers_none_for_a_hidden_row() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let snapshot = map.snapshot();

    assert_eq!(
        (0..7)
            .map(|row| snapshot.layer_row(row))
            .collect::<Vec<_>>(),
        [Some(2), Some(3), None, None, Some(0), Some(1), None]
    );
}

#[test]
fn shown_slots_hold_their_rows_and_the_cell_past_the_last() {
    let slots = |runs: &[(u32, u32)]| {
        let (_, mut map) = showing(runs);
        let snapshot = map.snapshot();
        let ranges = (0..snapshot.shown_slot_count())
            .map(|slot| snapshot.shown_slot_range(slot))
            .collect();
        let owners = [0, 8, 9, 19, 28, 29, 32].map(|offset| snapshot.shown_slot(offset));
        (spans(ranges), owners)
    };

    assert_eq!(
        [slots(&[(4, 6), (0, 2)]), slots(&[(6, 7)]), slots(&[])],
        [
            (
                vec![(19, 29), (0, 9)],
                [Some(1), Some(1), None, Some(0), Some(0), None, None]
            ),
            (
                vec![(29, 32)],
                [None, None, None, None, None, Some(0), Some(0)]
            ),
            (vec![(0, 32)], [Some(0); 7]),
        ],
        "a range reaches through its last row's newline, or the end of the text, and none set \
         leaves the whole buffer as range 0"
    );
}

#[test]
fn shown_byte_ranges_list_each_run_in_display_order() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let snapshot = map.snapshot();

    assert_eq!(
        [0..4, 1..3, 0..1, 1..1, 4..6].map(|rows| spans(snapshot.shown_byte_ranges(rows))),
        [
            vec![(19, 29), (0, 9)],
            vec![(24, 29), (0, 5)],
            vec![(19, 24)],
            Vec::new(),
            Vec::new(),
        ],
        "each run reaches the start of the real row after it"
    );
}

#[test]
fn shown_byte_ranges_without_ranges_is_the_row_span() {
    let mut map = create_display_map(SEVEN);
    let snapshot = map.snapshot();

    assert_eq!(
        [1..3, 5..9].map(|rows| spans(snapshot.shown_byte_ranges(rows))),
        [vec![(5, 13)], vec![(24, 32)]]
    );
}

#[test]
fn toggle_fold_on_a_hidden_row_folds_it() {
    let (_, mut map) = showing(&[(0, 2), (4, 6)]);
    map.toggle_fold(vec![Point::new(2, 1)..Point::new(2, 3)]);
    map.clear_shown_ranges();

    assert_eq!(
        chunk_text(&mut map),
        "zero\none\nt...\nthree\nfour\nfive\nsix"
    );
}

#[test]
fn toggle_fold_over_a_fold_that_renders_nothing_folds() {
    let (_, mut map) = showing(&[(0, 2), (4, 6)]);
    map.fold(vec![Point::new(1, 1)..Point::new(4, 2)]);
    map.toggle_fold(vec![Point::new(1, 2)..Point::new(1, 3)]);

    assert_eq!(chunk_text(&mut map), "zero\non...\nfour\nfive");
}

#[test]
fn toggle_fold_unfolds_a_fold_shown_out_of_file_order() {
    for placeholder in [false, true] {
        let (_, mut map) = showing(&[(4, 6), (0, 2)]);
        let range = Point::new(4, 1)..Point::new(4, 3);
        if placeholder {
            map.fold_with(vec![(range, FoldPlaceholder::default())]);
        } else {
            map.fold(vec![range]);
        }
        map.toggle_fold(vec![Point::new(4, 2)..Point::new(4, 3)]);

        assert_eq!(
            chunk_text(&mut map),
            "four\nfive\nzero\none",
            "folded with a placeholder: {placeholder}"
        );
    }
}

#[test]
fn rows_painted_one_at_a_time_color_ranges_shown_in_file_order() {
    let (_, mut map) = showing(&[(1, 2), (3, 5)]);
    highlight(&mut map, 7..14, HighlightStyle::default());

    let snapshot = map.snapshot();
    let mut cursor = snapshot.row_highlight_cursor(snapshot.highlighted_endpoints(0..3));
    let styled = |chunks: super::BlockChunks<'_>| {
        chunks
            .map(|chunk| (chunk.text.into_owned(), chunk.highlight_style.is_some()))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        (0..3)
            .map(|row| styled(snapshot.row_chunks(row, &mut cursor)))
            .collect::<Vec<_>>(),
        [
            vec![("on".to_string(), false), ("e".to_string(), true)],
            vec![("t".to_string(), true), ("hree".to_string(), false)],
            vec![("four".to_string(), false)],
        ],
        "the highlight runs from the e of one to the t of three"
    );
    assert_eq!(
        styled(snapshot.highlighted_chunks_cached(0..3, &mut None)),
        styled(snapshot.highlighted_chunks(0..3)),
        "the cached endpoints read the shown rows too"
    );
}

/// Highlight real bytes `range` of `map` in `style`, on one text layer.
fn highlight(map: &mut DisplayMap, range: Range<usize>, style: HighlightStyle) {
    let anchors = {
        let whole = map.buffer_snapshot();
        whole.anchor_at(range.start, stoat_text::Bias::Right)
            ..whole.anchor_at(range.end, stoat_text::Bias::Left)
    };
    let key = super::highlights::HighlightKey::layer(
        super::highlights::HighlightLayer::DocumentHighlightRead,
    );
    map.highlight_text(key, vec![anchors], style);
}

/// The text runs of each display row in `chunks`, each with the style it
/// paints in.
///
/// Runs split at each newline and join where the style holds, so the rows read
/// the same wherever the chunks fall.
fn styled_rows(chunks: super::BlockChunks<'_>) -> Vec<Vec<(String, Option<HighlightStyle>)>> {
    let mut rows = vec![Vec::new()];
    for chunk in chunks {
        for (index, piece) in chunk.text.split('\n').enumerate() {
            if index > 0 {
                rows.push(Vec::new());
            }
            if piece.is_empty() {
                continue;
            }

            let runs: &mut Vec<(String, Option<HighlightStyle>)> =
                rows.last_mut().expect("a row is open");
            match runs.last_mut() {
                Some((text, style)) if *style == chunk.highlight_style => text.push_str(piece),
                _ => runs.push((piece.to_string(), chunk.highlight_style.clone())),
            }
        }
    }
    rows
}

/// One row of [`styled_rows`], written with borrowed text.
fn row(chunks: &[(&str, Option<&HighlightStyle>)]) -> Vec<(String, Option<HighlightStyle>)> {
    chunks
        .iter()
        .map(|(text, style)| (text.to_string(), style.cloned()))
        .collect()
}

#[test]
fn token_color_follows_its_text_under_reorder() {
    let mut map = create_display_map(SEVEN);
    let bold = HighlightStyle {
        bold: Some(true),
        ..HighlightStyle::default()
    };
    let italic = HighlightStyle {
        italic: Some(true),
        ..HighlightStyle::default()
    };
    let (tokens, interner) = {
        let whole = map.buffer_snapshot();
        let mut interner = HighlightStyleInterner::default();
        let mut token = |range: Range<usize>, style: &HighlightStyle| SemanticTokenHighlight {
            range: whole.anchor_at(range.start, stoat_text::Bias::Right)
                ..whole.anchor_at(range.end, stoat_text::Bias::Left),
            style: interner.push(style.clone()),
        };
        let tokens: Arc<[SemanticTokenHighlight]> =
            Arc::from(vec![token(6..8, &italic), token(25..27, &bold)]);
        (tokens, Arc::new(interner))
    };
    map.set_semantic_token_highlights(BufferId::new(0), tokens, interner);
    let mut cache = None;
    styled_rows(map.snapshot().highlighted_chunks_cached(0..7, &mut cache));
    show(&mut map, &[(4, 6), (0, 2)]);

    assert_eq!(
        (
            styled_rows(map.snapshot().highlighted_chunks_cached(0..4, &mut cache)),
            cache.is_none(),
        ),
        (
            vec![
                row(&[("four", None)]),
                row(&[("f", None), ("iv", Some(&bold)), ("e", None)]),
                row(&[("zero", None)]),
                row(&[("o", None), ("ne", Some(&italic))]),
            ],
            true,
        ),
        "the cache a whole-buffer paint filled does not outlive the ranges"
    );
}

#[test]
fn a_highlight_spanning_a_hidden_run_ends_at_the_range_edge() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let style = HighlightStyle {
        bold: Some(true),
        ..HighlightStyle::default()
    };
    highlight(&mut map, 6..31, style.clone());
    let snapshot = map.snapshot();

    let rows = [
        row(&[("four", Some(&style))]),
        row(&[("five", Some(&style))]),
        row(&[("zero", None)]),
        row(&[("o", None), ("ne", Some(&style))]),
    ];
    assert_eq!(
        [
            snapshot.highlighted_chunks(0..4),
            snapshot.highlighted_chunks_cached(0..4, &mut None),
        ]
        .map(styled_rows),
        [rows.clone(), rows],
        "the shown parts of one highlight from the n of one to the i of six, through either build"
    );
}

#[test]
fn a_highlight_on_a_hidden_line_colors_nothing() {
    let (_, mut map) = showing(&[(4, 6), (0, 2)]);
    let style = HighlightStyle {
        bold: Some(true),
        ..HighlightStyle::default()
    };
    highlight(&mut map, 9..12, style);

    assert_eq!(
        styled_rows(map.snapshot().highlighted_chunks(0..4)),
        ["four", "five", "zero", "one"].map(|text| row(&[(text, None)]))
    );
}
