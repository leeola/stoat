//! The Commit Context tray at the foot of a commit message, laid out as data.
//!
//! A reader writing a commit message wants the commit's files, what it leaves
//! behind, and where the branch stands in view under the message. The tray's
//! texts and its geometry are computed here as data from the draft's context,
//! so the paint, the pool region, and the tests all read one answer.

use crate::render::{
    TypeScale,
    chrome::{self, SELECTED_ROW_RADIUS},
    editor,
    paint::{dim_rgb, style_rgb},
    picker::{self, ListWindow},
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    text,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{iter, ops::Range};
use stoat_state::{
    buffer::BufferId,
    commit_context::{
        BranchFacts, CommitContext, ContextFile, KindTag, RecentCommit, TraySelection,
    },
    commit_picker, file_tag,
    theme::{Theme, TypeRole, scope},
    workspace::Workspace,
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT};

/// The cell rows the message keeps under the tray whatever the tray wants.
pub const MIN_MESSAGE_ROWS: u16 = 6;

/// The commit rows the tray makes room for where its files column is shorter,
/// the board's six of twelve.
pub const RECENT_ROWS: usize = 6;

/// The branch row's height, the board's `height: 22px`.
const BRANCH_PX: u16 = 22;

/// A section head's height, the board's `height: 20px`.
const HEAD_PX: u16 = 20;

/// The key line's height, the board's `height: 24px`.
const KEY_PX: u16 = 24;

/// A hairline between the tray's bands, the board's `border-top: 1px`.
const RULE_PX: u16 = 1;

/// The pad over and under each section, the board's `padding: 4px 0`.
const SECTION_PAD_PX: u16 = 4;

/// The pad inside each end of a tray row, the board's `padding: 0 10px`.
const PAD_PX: u16 = 10;

/// The space between the parts of a tray row, the board's `gap: 8px`.
const GAP_PX: u16 = 8;

/// The gutter the commit rows end short of at the column's right edge, the
/// board's `padding-right: 8px` on the commit window.
const SCROLL_GUTTER_PX: u16 = 8;

/// The width of the commit list's track and thumb, the board's `width: 3px`.
const THUMB_PX: u16 = 3;

/// How far the track stands inside the column's right edge, the board's
/// `right: 2px`.
const THUMB_INSET_PX: u16 = 2;

/// The corner radius of the track and the thumb, the board's
/// `border-radius: 2px`.
const THUMB_RADIUS: u8 = 2;

/// The shortest thumb, which keeps a long list's thumb a mark one can see.
const THUMB_MIN_PX: u16 = 8;

/// The space between the key line's entries, the board's `gap: 14px`.
const KEY_GAP_PX: u16 = 14;

/// How far the selected file row's box stands inside its column, as a Modal
/// Plate's row stands inside its island.
const SELECTED_INSET_PX: u16 = 4;

/// The height of a File Kind Tag's box, the board's `line-height: 16px`.
const TAG_PX: u16 = 16;

/// How far a File Kind Tag's box stands under its row's top, which centers
/// the board's 16 px box in its 18 px row.
const TAG_TOP_PX: u16 = 1;

/// The pad inside each side of a File Kind Tag's box, the board's
/// `padding: 0 5px`.
const TAG_PAD_PX: u16 = 5;

/// The corner radius of a File Kind Tag's box, the board's
/// `border-radius: 4px`.
const TAG_RADIUS: u8 = 4;

/// The chars a File Kind Tag's box holds, the board's `width: 3ch`.
const TAG_CHARS: usize = 3;

/// The chars a line count's column holds, the board's `width: 4ch`.
const COUNT_CHARS: u16 = 4;

/// How far a left-out row's colors blend toward the tray's surface, the
/// board's `opacity: 0.55`.
const LEFT_OUT_FADE: f32 = 0.45;

/// The head over the staged files.
const STAGED_TITLE: &str = "Staged";

/// The head over the files the commit leaves out.
const LEFT_OUT_TITLE: &str = "Not in this commit";

/// The upstream on the tray's branch row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayUpstream {
    /// An arrow, a space, and the upstream's short name.
    pub name: String,
    pub ahead: usize,
    pub behind: usize,
}

/// The tray's branch row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayBranch {
    pub name: String,
    /// `None` for a branch that tracks no upstream.
    pub upstream: Option<TrayUpstream>,
    /// The note at the row's right end, such as `12 ahead of main` and the
    /// last push's age, empty when the branch has neither.
    pub note: String,
}

/// One file row of the tray, with its File Kind Tag and its line counts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayFile {
    /// The tag's three letters.
    pub tag: &'static str,
    /// The scope of the tag's box.
    pub tag_scope: &'static str,
    /// The scope the tag's text takes where the theme gives it no box.
    pub tag_mark: &'static str,
    /// The path's directories through the last `/`, empty for a file at the
    /// repository's root.
    pub dir: String,
    /// The file name up to the extension its type tag colors, or the whole
    /// name for a file with no type tag.
    pub stem: String,
    pub suffix: String,
    /// The type tag's scope, which colors the suffix.
    pub suffix_scope: Option<&'static str>,
    /// The added lines behind a plus sign, empty at zero so the column stays
    /// empty.
    pub added: String,
    /// The deleted lines behind a minus sign, empty at zero.
    pub deleted: String,
}

/// One commit row of the tray.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayCommit {
    pub sha: String,
    /// The summary's conventional-commit prefix, such as `feat(stoat_kit):`,
    /// which draws in a color of its own.
    pub prefix: String,
    pub subject: String,
    /// The commit's age, such as `8m` or `3d`.
    pub age: String,
}

/// The texts and the state the tray draws, read off the open commit draft.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayModel {
    /// The message buffer whose pane draws the tray.
    pub buffer: BufferId,
    /// Whether the tray takes the keys in place of the message.
    pub focused: bool,
    /// The selected file row, an index over the staged rows followed by the
    /// left-out rows.
    pub selected: usize,
    /// `None` for a detached HEAD, which draws no branch row.
    pub branch: Option<TrayBranch>,
    pub staged: Vec<TrayFile>,
    /// The Staged head's file count, added lines, and deleted lines.
    pub staged_meta: (String, String, String),
    pub left_out: Vec<TrayFile>,
    /// The left-out head's file count.
    pub left_out_meta: String,
    /// The right column's head, such as `Recent on ermine-diffs`.
    pub recent_title: String,
    /// The count since `main` beside the right column's head, empty when the
    /// branch measures against no `main`.
    pub recent_meta: String,
    pub recent: Vec<TrayCommit>,
    /// The commit the right column starts at, which the layout holds inside
    /// the list.
    pub recent_first: usize,
    /// The key line's commands, each with what it does.
    pub keys: Vec<(&'static str, &'static str)>,
    /// The cell and the bits of the display scale the model is drawn at, or
    /// `None` in cells. The scale is held as bits so the model hashes.
    pub pixel_rows: Option<([u16; 2], u32)>,
}

impl TrayModel {
    /// The row metrics the model is drawn at, or `None` in cells.
    pub fn metrics(&self) -> Option<RowMetrics> {
        self.pixel_rows.map(|(cell, bits)| RowMetrics {
            cell,
            scale: f32::from_bits(bits),
        })
    }
}

/// How the tray is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrayLook {
    /// Every board row takes one cell row, and the hairlines and the pads are
    /// dropped.
    Cells,
    /// The board's px at `metrics`, inside the pane's island, which stands
    /// `reach` physical px outside the area on each side, top, right, bottom,
    /// then left. `scales` are the theme's Small then Ui type scales.
    Pixels {
        metrics: RowMetrics,
        reach: [i32; 4],
        scales: [u16; 2],
    },
}

/// Where the tray stands in physical px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrayPixels {
    pub metrics: RowMetrics,
    /// The Small then the Ui type scale, which a file row's tag and then its
    /// path and counts draw at.
    pub scales: [u16; 2],
    /// The px from the area's top to the tray's top rule.
    pub top: u32,
    /// The height of the tray's two columns.
    pub columns: u32,
    /// The px from the area's left edge to the island's.
    pub left: i32,
    /// The island's width.
    pub width: u32,
}

/// How much of the pane the tray takes and which of its rows draw.
#[derive(Clone, Debug, PartialEq)]
pub struct TrayLayout {
    /// The cell rows the tray keeps at the foot of the area.
    pub rows: u16,
    /// The files that draw, a window over the staged files followed by the
    /// left-out files that holds the selected file.
    ///
    /// The window holds whole files, save a selected file taller than the
    /// room, which draws the rows that fit.
    pub files: Range<usize>,
    /// The rows the window's files draw on, more than its files where a
    /// long path wraps.
    pub file_rows: u16,
    /// The commits that draw, a window over [`TrayModel::recent`].
    pub commits: Range<usize>,
    /// The room that a file row has for its path between its tag and its
    /// counts, in chars where the path draws as a run, and in cells otherwise.
    pub path_chars: usize,
    /// The tray in px, or `None` in cells.
    pub pixels: Option<TrayPixels>,
}

/// The colors the tray draws in, faded toward the editor surface with the
/// pane, and the theme a file row reads its own colors from.
struct Inks<'a> {
    theme: &'a Theme,
    /// The editor surface and how far toward it the pane fades, or `None` for
    /// a theme whose editor surface has no RGB color.
    fade: Option<([u8; 3], f32)>,
    surface: [u8; 3],
    rule: [u8; 3],
    text: [u8; 3],
    muted: [u8; 3],
    branch: [u8; 3],
    ahead: [u8; 3],
    behind: [u8; 3],
    added: [u8; 3],
    deleted: [u8; 3],
    /// The selected file row's box, or `None` for a theme whose list
    /// selection has no RGB background.
    selected: Option<[u8; 3]>,
    sha: [u8; 3],
    /// A commit subject's conventional prefix, which takes the summary's
    /// color under a theme that leaves the prefix's scope unset.
    prefix: [u8; 3],
    /// The rest of the newest commit's subject.
    summary: [u8; 3],
    /// The rest of every older commit's subject.
    dim: [u8; 3],
    age: [u8; 3],
    /// A command on the key line.
    key: [u8; 3],
    /// The Wrap Mark that opens each later line of a long path.
    wrap: [u8; 3],
    /// The thumb of a commit list longer than its window.
    thumb: [u8; 3],
}

/// The colors of one file row of the tray.
struct RowInks {
    tag: [u8; 3],
    /// The tag's box, or `None` for a tag style with no RGB background.
    tag_box: Option<[u8; 3]>,
    dir: [u8; 3],
    stem: [u8; 3],
    suffix: [u8; 3],
    added: [u8; 3],
    deleted: [u8; 3],
    wrap: [u8; 3],
}

impl<'a> Inks<'a> {
    /// The tray's colors under `theme`, blended toward the editor surface by
    /// `dim`, or `None` for a theme whose text or surface has no RGB color.
    ///
    /// A scope with no RGB foreground takes the text's color.
    fn of(theme: &'a Theme, dim: f32) -> Option<Inks<'a>> {
        let fg = |name| style_rgb(theme.try_get(name).and_then(|style| style.fg));
        let bg = |name| style_rgb(theme.try_get(name).and_then(|style| style.bg));
        let text = fg(scope::UI_TEXT)?;
        let editor = bg(scope::UI_BACKGROUND);
        let surface = bg(scope::UI_COMMIT_TRAY).or(editor)?;
        let fade = editor.map(|editor| (editor, dim));
        let pane = |rgb| fade_toward(fade, rgb);
        let ink = |name| pane(fg(name).unwrap_or(text));
        let rule = fg(scope::UI_DIVIDER)
            .or_else(|| fg(scope::UI_BORDER_INACTIVE))
            .unwrap_or(text);
        Some(Inks {
            theme,
            fade,
            surface: pane(surface),
            rule: pane(rule),
            text: pane(text),
            muted: ink(scope::UI_TEXT_MUTED),
            branch: ink(scope::UI_COMMIT_TRAY_BRANCH),
            ahead: ink(scope::UI_BADGE_COMPLETE),
            behind: ink(scope::UI_BADGE_ACTIVE),
            added: ink(scope::DIFF_ADDED),
            deleted: ink(scope::DIFF_DELETED),
            selected: style_rgb(theme.list_selected(scope::UI_SELECTION).bg).map(pane),
            sha: ink(scope::VCS_COMMIT_SHA),
            prefix: pane(
                fg(scope::VCS_COMMIT_PREFIX)
                    .or_else(|| fg(scope::VCS_COMMIT_SUMMARY))
                    .unwrap_or(text),
            ),
            summary: ink(scope::VCS_COMMIT_SUMMARY),
            dim: ink(scope::UI_TEXT_DIM),
            age: ink(scope::VCS_COMMIT_METADATA),
            key: ink(scope::UI_KEY_LABEL),
            wrap: pane(style_rgb(editor::wrap_mark_style(theme).fg).unwrap_or(text)),
            thumb: pane(
                fg(scope::UI_COMMIT_TRAY_THUMB)
                    .or_else(|| fg(scope::UI_TEXT_MUTED))
                    .unwrap_or(text),
            ),
        })
    }

    /// The colors of `file`'s row, each faded toward the tray's surface under
    /// `left_out`.
    ///
    /// The tag takes its kind's tag style and the suffix its type tag's
    /// foreground, each faded with the pane, and a scope with no RGB
    /// foreground takes the text's color.
    fn row(&self, file: &TrayFile, left_out: bool) -> RowInks {
        let pane = |color| style_rgb(color).map(|rgb| fade_toward(self.fade, rgb));
        let tag = self.theme.tag_style(file.tag_scope, file.tag_mark);
        let suffix = file
            .suffix_scope
            .and_then(|name| pane(self.theme.try_get(name).and_then(|style| style.fg)));
        let row = |rgb| match left_out {
            true => self.faded(rgb),
            false => rgb,
        };
        RowInks {
            tag: row(pane(tag.fg).unwrap_or(self.text)),
            tag_box: pane(tag.bg).map(row),
            dir: row(self.muted),
            stem: row(self.text),
            suffix: row(suffix.unwrap_or(self.text)),
            added: row(self.added),
            deleted: row(self.deleted),
            wrap: row(self.wrap),
        }
    }

    /// `rgb` on a row the commit leaves out, blended toward the tray's
    /// surface.
    fn faded(&self, rgb: [u8; 3]) -> [u8; 3] {
        dim_rgb(rgb, self.surface, LEFT_OUT_FADE)
    }

    /// The ink of an ahead or behind count, `ink` but muted at zero.
    fn count(&self, count: usize, ink: [u8; 3]) -> [u8; 3] {
        match count {
            0 => self.muted,
            _ => ink,
        }
    }
}

/// A section of the tray's left column, a head over the files on one side of
/// the commit.
struct Section<'a> {
    title: &'static str,
    /// The head's file count and its added and deleted lines, each count empty
    /// where the head shows none.
    meta: (&'a str, &'a str, &'a str),
    files: &'a [TrayFile],
    /// The selection index of the section's first row.
    first: usize,
    left_out: bool,
}

impl<'a> Section<'a> {
    /// The section's rows that the window `files` holds, each with its
    /// selection index.
    fn rows(&self, files: &Range<usize>) -> impl Iterator<Item = (usize, &'a TrayFile)> {
        let (first, files) = (self.first, files.clone());
        self.files
            .iter()
            .enumerate()
            .map(move |(at, file)| (first + at, file))
            .filter(move |(index, _)| files.contains(index))
    }
}

/// A column of the pixel tray, the edges it draws between and the line it
/// last placed on `area`.
struct PixelColumn<'a> {
    m: RowMetrics,
    area: Rect,
    inks: &'a Inks<'a>,
    /// The column's left and right edges in physical px from the area's left.
    left: i64,
    right: i64,
    /// Where a file row's parts stand between the column's edges.
    columns: RowColumns,
    /// The Small then the Ui type scale, which a file row's tag and then its
    /// path and counts draw at.
    scales: [u16; 2],
    placer: Placer,
}

impl PixelColumn<'_> {
    /// The sixteenths across nearest `x` physical px from the area's left,
    /// held at the area's left edge.
    fn col(&self, x: i64) -> u16 {
        u16::try_from(sixteenths(&self.m, x)).unwrap_or(0)
    }

    /// Draw a head of `title` and `meta` under its pad at `y` px.
    ///
    /// The title draws bold from the row's pad. The meta ends at the row's
    /// other pad, and draws only where it clears the title by the gap.
    fn head<S: AsRef<str>>(
        &mut self,
        title: &str,
        meta: &[(S, Style)],
        y: u32,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let m = self.m;
        let pad = i64::from(m.px(PAD_PX));
        let scale = self.inks.theme.type_scale(TypeRole::Caption);
        let middle = m.px(HEAD_PX).saturating_sub(u32::from(m.cell[1])) / 2;
        let line = self.placer.line(&m, self.area, y + middle, scene);

        let title = [(title, in_color(self.inks.text).add_modifier(Modifier::BOLD))];
        let start = self.col(self.left + pad);
        let text = self.inks.text;
        let end = pixel_rows::emit_spans(&title, start, scale, line, text, buf, scene);

        let width = text_run::advance_sixteenths(span_chars(meta), scale);
        let start = self.col(self.right - pad).saturating_sub(width);
        if start >= end.saturating_add(m.cols(GAP_PX)) {
            pixel_rows::emit_spans(meta, start, scale, line, text, buf, scene);
        }
    }

    /// Draw `commit`'s row with its top at `y` px, the newest commit's under
    /// `first`.
    ///
    /// The sha stands at the row's pad and the subject the gap after it. The
    /// age ends the scroll gutter and the pad inside the column's right edge,
    /// and the subject cuts to end the gap short of it.
    fn commit_row(
        &mut self,
        commit: &TrayCommit,
        first: bool,
        y: u32,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let m = self.m;
        let pad = i64::from(m.px(PAD_PX));
        let theme = self.inks.theme;
        let (ui, caption) = (
            theme.type_scale(TypeRole::Ui),
            theme.type_scale(TypeRole::Caption),
        );
        let line = self.placer.line(&m, self.area, y, scene);

        let sha = [(commit.sha.as_str(), in_color(self.inks.sha))];
        let start = self.col(self.left + pad);
        let sha_end = pixel_rows::emit_spans(&sha, start, ui, line, self.inks.sha, buf, scene);

        let gap = m.cols(GAP_PX);
        let age_width = text_run::advance_sixteenths(commit.age.chars().count(), caption);
        let age_end = self.right - i64::from(m.px(SCROLL_GUTTER_PX)) - pad;
        let age_col = self.col(age_end).saturating_sub(age_width);
        let subject_col = sha_end + gap;
        let room = age_col.saturating_sub(gap).saturating_sub(subject_col);
        let subject = cut_spans(
            &subject_spans(commit, first, self.inks),
            pixel_rows::chars_within(room, ui),
            |_| 1,
        );
        let text = self.inks.text;
        pixel_rows::emit_spans(&subject, subject_col, ui, line, text, buf, scene);

        let age = [(commit.age.as_str(), in_color(self.inks.age))];
        pixel_rows::emit_spans(&age, age_col, caption, line, self.inks.age, buf, scene);
    }

    /// Draw `file`'s rows with the first's top at `y` px, selected under
    /// `selected` and faded toward the tray's surface under `left_out`.
    ///
    /// `starts` holds the char each line of the path starts at, and the file
    /// draws its first `rows` lines. The first row holds the tag, the path's
    /// first line, and the counts. Each later row holds the Wrap Mark two
    /// chars past the path's start and its line [`picker::WRAP_INDENT`] chars
    /// past it.
    ///
    /// A selected file's box stands under the text of every row it draws,
    /// and the tag's text stands on its own box. The path ends the gap left
    /// of the plus column, and each count ends its column, the minus column
    /// at the row's pad.
    fn file_row(
        &mut self,
        file: &TrayFile,
        (selected, left_out): (bool, bool),
        (starts, rows): (&[usize], u32),
        y: u32,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let m = self.m;
        let px = |logical| i64::from(m.px(logical));
        let [small, ui] = self.scales;
        let columns = self.columns;
        let colors = self.inks.row(file, left_out);

        if selected && let Some(color) = self.inks.selected {
            let from = sixteenths(&m, self.left + px(SELECTED_INSET_PX));
            let to = sixteenths(&m, self.right - px(SELECTED_INSET_PX));
            let bar = PixelBar {
                x: from,
                y,
                width: u16::try_from(i32::from(to) - i32::from(from)).unwrap_or(0),
                height: u16::try_from(16 * rows).unwrap_or(u16::MAX),
                color,
                radius: SELECTED_ROW_RADIUS,
                corners: 0,
            };
            pixel_rows::bar(&mut self.placer, &m, self.area, &bar, buf, scene);
        }
        if let Some(color) = colors.tag_box {
            let bar = PixelBar {
                x: i16::try_from(columns.tag).unwrap_or(i16::MAX),
                y: y + m.px(TAG_TOP_PX),
                width: columns.tag_width,
                height: m.rows16(TAG_PX),
                color,
                radius: TAG_RADIUS,
                corners: 0,
            };
            pixel_rows::bar(&mut self.placer, &m, self.area, &bar, buf, scene);
        }

        let line = self.placer.line(&m, self.area, y, scene);
        let tag = [(file.tag, in_color(colors.tag))];
        let tag_text = columns.tag + m.cols(TAG_PAD_PX);
        pixel_rows::emit_spans(&tag, tag_text, small, line, colors.tag, buf, scene);

        let total = path_label(file).chars().count();
        let line_end = |at: usize| starts.get(at + 1).copied().unwrap_or(total);
        let first = line_spans(file, &colors, 0..line_end(0));
        pixel_rows::emit_spans(&first, columns.path, ui, line, colors.stem, buf, scene);

        let counts = [
            (&file.added, columns.plus_end, colors.added),
            (&file.deleted, columns.minus_end, colors.deleted),
        ];
        for (count, end, color) in counts {
            let start = end.saturating_sub(text_run::advance_sixteenths(count.chars().count(), ui));
            let span = [(count, in_color(color))];
            pixel_rows::emit_spans(&span, start, ui, line, color, buf, scene);
        }

        let mark = [("\u{21b3}", in_color(colors.wrap))];
        let mark_col = columns.path + text_run::advance_sixteenths(2, ui);
        let indent = usize::from(picker::WRAP_INDENT);
        let text_col = columns.path + text_run::advance_sixteenths(indent, ui);
        for (at, top) in (1..).zip(1..rows) {
            let line = self
                .placer
                .line(&m, self.area, y + top * u32::from(m.cell[1]), scene);
            pixel_rows::emit_spans(&mark, mark_col, ui, line, colors.wrap, buf, scene);
            let spans = line_spans(file, &colors, starts[at]..line_end(at));
            pixel_rows::emit_spans(&spans, text_col, ui, line, colors.stem, buf, scene);
        }
    }
}

/// The tray of `ws`'s open commit draft.
///
/// `None` with no draft, while the draft's first context read is still
/// queued, and while its file is not open. `now_epoch` dates the commits and
/// the last push, and `pixel_rows` is the look the tray draws at.
pub fn tray_model(
    ws: &Workspace,
    now_epoch: i64,
    pixel_rows: Option<RowMetrics>,
) -> Option<TrayModel> {
    let wait = ws.commit_wait.as_ref()?;
    let context = wait.context.as_ref()?;
    let buffer = ws.commit_draft_buffer()?;
    Some(model_of(
        buffer,
        context,
        wait.tray,
        wait.draft.amend,
        now_epoch,
        pixel_rows,
    ))
}

/// The tray of `context` over the message in `buffer`, with the tray's
/// `selection` and the draft's kind.
///
/// `now_epoch` dates the commits and the last push, and `pixel_rows` is the
/// look the tray draws at.
pub fn model_of(
    buffer: BufferId,
    context: &CommitContext,
    selection: TraySelection,
    amend: bool,
    now_epoch: i64,
    pixel_rows: Option<RowMetrics>,
) -> TrayModel {
    let (added, deleted) = context.staged_lines();
    let branch_name = context
        .branch
        .as_ref()
        .map_or("HEAD", |branch| branch.name.as_str());
    TrayModel {
        buffer,
        focused: selection.focused,
        selected: selection.selected,
        branch: context
            .branch
            .as_ref()
            .map(|branch| tray_branch(branch, context.since_main, now_epoch)),
        staged: context.staged.iter().map(tray_file).collect(),
        staged_meta: (
            files_label(context.staged.len()),
            count('+', added),
            count('\u{2212}', deleted),
        ),
        left_out: context.left_out.iter().map(tray_file).collect(),
        left_out_meta: files_label(context.left_out.len()),
        recent_title: format!("Recent on {branch_name}"),
        recent_meta: context
            .since_main
            .map_or_else(String::new, |since| format!("since main \u{b7} {since}")),
        recent: context
            .recent
            .iter()
            .map(|commit| tray_commit(commit, now_epoch))
            .collect(),
        recent_first: selection.recent_scroll,
        keys: keys_of(amend, selection.focused),
        pixel_rows: pixel_rows.map(|metrics| (metrics.cell, metrics.scale.to_bits())),
    }
}

/// The tray's layout over `area`, the pane's text area, or `None` for a pane
/// too short for it, whose message keeps every row.
///
/// The tray takes at most half the area and leaves the message
/// [`MIN_MESSAGE_ROWS`] rows. Its left column scrolls to keep the selected file
/// row in view. Its right column draws the commits that fit the height its
/// columns take, from [`TrayModel::recent_first`], held so the window ends at
/// the last commit.
pub fn tray_layout(model: &TrayModel, area: Rect, look: TrayLook) -> Option<TrayLayout> {
    // Every board row is a cell row in cells, so one computation serves both
    // looks over the sizes of the tray's parts.
    let (cell, rule, branch, head, pad, key, below) = match look {
        TrayLook::Cells => (1, 0, 1, 1, 0, 1, 0),
        TrayLook::Pixels { metrics, reach, .. } => {
            let px = |logical| i64::from(metrics.px(logical));
            (
                i64::from(metrics.cell[1]).max(1),
                px(RULE_PX),
                px(BRANCH_PX),
                px(HEAD_PX),
                px(SECTION_PAD_PX),
                px(KEY_PX),
                i64::from(reach[2]),
            )
        },
    };
    let branch_row = match model.branch {
        Some(_) => branch + rule,
        None => 0,
    };
    let chrome = rule + branch_row + rule + key;
    let section = head + 2 * pad;
    let fixed = match model.left_out.is_empty() {
        true => section,
        false => 2 * section,
    };
    let files = model.staged.len() + model.left_out.len();
    let want = model.recent.len().min(RECENT_ROWS);

    let max_rows = (area.height / 2).min(area.height.saturating_sub(MIN_MESSAGE_ROWS));
    let room = i64::from(max_rows) * cell + below - chrome;
    let fit = (room - fixed).div_euclid(cell);
    if room < fixed || (files > 0 && fit < 1) {
        return None;
    }

    // A path's room decides the rows each file takes, so the island stands
    // before the tray's height is known, and its top and columns follow.
    let island = match look {
        TrayLook::Cells => None,
        TrayLook::Pixels {
            metrics,
            reach,
            scales,
        } => Some(TrayPixels {
            metrics,
            scales,
            top: 0,
            columns: 0,
            left: -reach[3],
            width: u32::try_from(
                i64::from(area.width) * i64::from(metrics.cell[0])
                    + i64::from(reach[1])
                    + i64::from(reach[3]),
            )
            .unwrap_or(0),
        }),
    };
    let (path_chars, columns): (_, fn(char) -> usize) = match &island {
        None => (
            cell_path_chars((area.width / 2).saturating_sub(1)),
            text::char_width,
        ),
        Some(p) => {
            let (left, right) = files_column(p);
            (
                pixel_row_columns(&p.metrics, left, right, p.scales).chars,
                |_| 1,
            )
        },
    };

    let fit = u32::try_from(fit).unwrap_or(0);
    let window = file_window(model, path_chars, columns, fit);
    let file_rows = window.heights.iter().sum::<u32>().min(fit);
    let least = want.min(usize::try_from((room - section).div_euclid(cell)).unwrap_or(0));
    let columns = (fixed + i64::from(file_rows) * cell).max(section + least as i64 * cell);
    let shown = model
        .recent
        .len()
        .min(usize::try_from((columns - section).div_euclid(cell)).unwrap_or(0));
    let first = model.recent_first.min(model.recent.len() - shown);
    let total = chrome + columns;
    let rows = (total - below + cell - 1).div_euclid(cell).max(1);

    let pixels = island.map(|p| TrayPixels {
        top: u32::try_from(i64::from(area.height) * cell + below - total).unwrap_or(0),
        columns: u32::try_from(columns).unwrap_or(0),
        ..p
    });
    Some(TrayLayout {
        rows: u16::try_from(rows).unwrap_or(u16::MAX),
        files: window.first..window.first + window.heights.len(),
        file_rows: u16::try_from(file_rows).unwrap_or(u16::MAX),
        commits: first..first + shown,
        path_chars,
        pixels,
    })
}

/// The window of `model`'s files in `fit` rows around the selected file,
/// each file taking the rows its path wraps to at `path_chars`, as
/// [`path_lines`] breaks it.
///
/// The window holds whole files. A file after the selected one joins only
/// when all its rows fit, and a selected file taller than `fit` stands alone.
fn file_window(
    model: &TrayModel,
    path_chars: usize,
    columns: fn(char) -> usize,
    fit: u32,
) -> ListWindow {
    let mut starts = Vec::new();
    let heights: Vec<u32> = model
        .staged
        .iter()
        .chain(&model.left_out)
        .map(|file| {
            path_lines(file, path_chars, columns, &mut starts);
            u32::try_from(starts.len()).unwrap_or(u32::MAX)
        })
        .collect();

    let mut window = picker::window_from(heights.len(), model.selected, fit, |file| heights[file]);
    while window.heights.iter().sum::<u32>() > fit
        && window.first + window.heights.len() > model.selected + 1
    {
        window.heights.pop();
    }
    window
}

/// Draw the tray of `model` at the foot of `area`, the pane's content area, as
/// `layout` places it.
///
/// In px the tray writes no cell. Its surface is one bar from its top rule to
/// the island's foot, rounded at its bottom corners by `radius`, with its
/// rules, its branch row, its two columns, and its key line over it, each
/// faded toward the editor surface by `dim` as the pane's cells fade. In cells
/// the tray's rows blank to its surface and each board row takes one cell row,
/// which the pane's own fade then covers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_tray(
    model: &TrayModel,
    layout: &TrayLayout,
    area: Rect,
    dim: f32,
    radius: u8,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    match layout.pixels {
        Some(pixels) => {
            let Some(inks) = Inks::of(theme, dim) else {
                return;
            };
            let scale = theme.type_scale(TypeRole::Ui);
            pixel_tray(model, pixels, area, &inks, (radius, scale), buf, scene);
            pixel_files(model, layout, pixels, area, &inks, buf, scene);
            pixel_commits(
                model,
                layout.commits.clone(),
                pixels,
                area,
                &inks,
                buf,
                scene,
            );
            pixel_keys(model, pixels, area, &inks, buf, scene);
        },
        // The pane fades its cells after the tray paints them, so the cells
        // take the theme's colors and fade once with the rest.
        None => {
            let Some(inks) = Inks::of(theme, 0.0) else {
                return;
            };
            cell_tray(model, layout, area, &inks, buf, scene);
        },
    }
}

/// Draw the surface, the rules, and the branch row of the tray of `model` in
/// px at `p` over `area`, its surface rounded by `radius` and its branch row's
/// runs at `scale`.
fn pixel_tray(
    model: &TrayModel,
    p: TrayPixels,
    area: Rect,
    inks: &Inks<'_>,
    (radius, scale): (u8, u16),
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = p.metrics;
    let px = |logical| m.px(logical);
    let s16 = |x| sixteenths(&m, x);
    let (x0, x1) = (i64::from(p.left), i64::from(p.left) + i64::from(p.width));
    let (left, right) = (s16(x0), s16(x1));
    let width = u16::try_from(i32::from(right) - i32::from(left)).unwrap_or(0);

    let columns_top = columns_top(model, &p);
    let foot = columns_top + p.columns + px(RULE_PX) + px(KEY_PX);
    let mut placer = Placer::default();

    // One bar from the top rule to the island's foot holds the tray's
    // surface. The top stands off the cell grid and the foot reaches under the
    // pane's last row, which no cell can cover.
    let line = placer.line(&m, area, p.top, scene);
    Bar {
        x: left,
        y: 0,
        width,
        height: m.px_rows16(foot - p.top),
        color: inks.surface,
        radius,
        corners: CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT,
    }
    .render(line, buf, scene);

    let mut rules = vec![p.top];
    if model.branch.is_some() {
        rules.push(p.top + px(RULE_PX) + px(BRANCH_PX));
    }
    rules.push(columns_top + p.columns);
    for y in rules {
        let rule = PixelBar {
            x: left,
            y,
            width,
            height: m.rows16(RULE_PX).max(1),
            color: inks.rule,
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(&mut placer, &m, area, &rule, buf, scene);
    }
    let split = PixelBar {
        x: s16(x0 + i64::from(p.width) / 2 - i64::from(px(RULE_PX))),
        y: columns_top,
        width: m.cols(RULE_PX).max(1),
        height: m.px_rows16(p.columns),
        color: inks.rule,
        radius: 0,
        corners: 0,
    };
    pixel_rows::bar(&mut placer, &m, area, &split, buf, scene);

    if let Some(branch) = &model.branch {
        let middle = px(BRANCH_PX).saturating_sub(u32::from(m.cell[1])) / 2;
        let line = placer.line(&m, area, p.top + px(RULE_PX) + middle, scene);
        let gap = i32::from(m.cols(GAP_PX));
        let mut run = |text: &str, color, bold, col: i32| {
            TextRun {
                col: i16::try_from(col).unwrap_or(i16::MAX),
                row: 0,
                scale,
                color,
                bg: None,
                bold,
                italic: false,
                text,
                follow: 0,
                anchor: None,
            }
            .render(line, buf, scene);
            col + i32::from(text_run::advance_sixteenths(text.chars().count(), scale))
        };

        let mut end = run(
            &branch.name,
            inks.branch,
            true,
            i32::from(s16(x0 + i64::from(px(PAD_PX)))),
        );
        if let Some(upstream) = &branch.upstream {
            end = run(&upstream.name, inks.muted, false, end + gap);
            let ahead = format!("\u{2191}{}", upstream.ahead);
            end = run(
                &ahead,
                inks.count(upstream.ahead, inks.ahead),
                false,
                end + gap,
            );
            let behind = format!("\u{2193}{}", upstream.behind);
            end = run(
                &behind,
                inks.count(upstream.behind, inks.behind),
                false,
                end + gap,
            );
        }
        let note_end = i32::from(s16(x1 - i64::from(px(PAD_PX))));
        let note = note_end
            - i32::from(text_run::advance_sixteenths(
                branch.note.chars().count(),
                scale,
            ));
        if !branch.note.is_empty() && note >= end + gap {
            run(&branch.note, inks.muted, false, note);
        }
    }
    placer.end(scene);
}

/// Draw the left column of the tray of `model` in px at `p` over `area`.
///
/// Each section draws its head, then the files of `layout`'s window, so a
/// section whose files all scroll out of the window still draws its head. A
/// file draws the rows its path takes while the window's rows last.
fn pixel_files(
    model: &TrayModel,
    layout: &TrayLayout,
    p: TrayPixels,
    area: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = p.metrics;
    let (left, right) = files_column(&p);
    let mut column = PixelColumn {
        m,
        area,
        inks,
        left,
        right,
        columns: pixel_row_columns(&m, left, right, p.scales),
        scales: p.scales,
        placer: Placer::default(),
    };

    let mut y = columns_top(model, &p);
    let mut budget = u32::from(layout.file_rows);
    let mut starts = Vec::new();
    for section in sections(model) {
        y += m.px(SECTION_PAD_PX);
        column.head(section.title, &meta_spans(&section, inks), y, buf, scene);
        y += m.px(HEAD_PX);
        for (index, file) in section.rows(&layout.files) {
            path_lines(file, layout.path_chars, |_| 1, &mut starts);
            let rows = u32::try_from(starts.len()).unwrap_or(u32::MAX).min(budget);
            budget -= rows;

            let selected = model.focused && index == model.selected;
            let lines = (&starts[..], rows);
            column.file_row(file, (selected, section.left_out), lines, y, buf, scene);
            y += rows * u32::from(m.cell[1]);
        }
        y += m.px(SECTION_PAD_PX);
    }
    column.placer.end(scene);
}

/// Draw the right column of the tray of `model` in px at `p` over `area`, a
/// head over the window `commits` of the branch's recent commits.
///
/// The rows end the scroll gutter short of the column's right edge. A list
/// longer than its window draws a track in the rule color down the window,
/// 2 px inside that edge, and over it a thumb as long as the share of the list
/// that shows, never under 8 px, whose place along the track follows the
/// window's place in the list.
fn pixel_commits(
    model: &TrayModel,
    commits: Range<usize>,
    p: TrayPixels,
    area: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = p.metrics;
    let (left, right) = (
        i64::from(p.left) + i64::from(p.width) / 2,
        i64::from(p.left) + i64::from(p.width),
    );
    let mut column = PixelColumn {
        m,
        area,
        inks,
        left,
        right,
        columns: pixel_row_columns(&m, left, right, p.scales),
        scales: p.scales,
        placer: Placer::default(),
    };

    let mut y = columns_top(model, &p) + m.px(SECTION_PAD_PX);
    let meta = recent_meta(model, &commits, inks);
    column.head(&model.recent_title, &meta, y, buf, scene);
    y += m.px(HEAD_PX);
    let top = y;
    let rows = model.recent.iter().enumerate().skip(commits.start);
    for (index, commit) in rows.take(commits.len()) {
        column.commit_row(commit, index == 0, y, buf, scene);
        y += u32::from(m.cell[1]);
    }

    if commits.len() < model.recent.len() {
        let window = commits.len() as u32 * u32::from(m.cell[1]);
        let thumb = (window * commits.len() as u32 / model.recent.len() as u32)
            .max(m.px(THUMB_MIN_PX))
            .min(window);
        let travel = u64::from(window - thumb) * commits.start as u64
            / (model.recent.len() - commits.len()) as u64;
        let x = sixteenths(
            &m,
            right - i64::from(m.px(THUMB_INSET_PX)) - i64::from(m.px(THUMB_PX)),
        );
        let bar = |y, height, color| PixelBar {
            x,
            y,
            width: m.cols(THUMB_PX).max(1),
            height: m.px_rows16(height),
            color,
            radius: THUMB_RADIUS,
            corners: 0,
        };
        for bar in [
            bar(top, window, inks.rule),
            bar(top + travel as u32, thumb, inks.thumb),
        ] {
            pixel_rows::bar(&mut column.placer, &m, area, &bar, buf, scene);
        }
    }
    column.placer.end(scene);
}

/// Draw the key line of the tray of `model` in px at `p` over `area`, under
/// the rule over the key line.
///
/// Each entry is its key in the key color and, one space on, its word in the
/// muted color, with the board's gap before the next entry. Entries drop from
/// the end where the line would pass the row's pad.
fn pixel_keys(
    model: &TrayModel,
    p: TrayPixels,
    area: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = p.metrics;
    let px = |logical| m.px(logical);
    let col = |x: i64| u16::try_from(sixteenths(&m, x)).unwrap_or(0);
    let scale = inks.theme.type_scale(TypeRole::Caption);
    let (x0, x1) = (i64::from(p.left), i64::from(p.left) + i64::from(p.width));
    let middle = px(KEY_PX).saturating_sub(u32::from(m.cell[1])) / 2;
    let mut placer = Placer::default();
    let y = columns_top(model, &p) + p.columns + px(RULE_PX) + middle;
    let line = placer.line(&m, area, y, scene);

    let end = col(x1 - i64::from(px(PAD_PX)));
    let mut start = col(x0 + i64::from(px(PAD_PX)));
    for &(key, word) in &model.keys {
        let entry = key_spans(key, word, inks);
        let width = text_run::advance_sixteenths(span_chars(&entry), scale);
        if start.saturating_add(width) > end {
            break;
        }
        let drawn = pixel_rows::emit_spans(&entry, start, scale, line, inks.muted, buf, scene);
        start = drawn.saturating_add(m.cols(KEY_GAP_PX));
    }
    placer.end(scene);
}

/// Draw the tray of `model` in the rows `layout` keeps at the foot of `area`,
/// each board row one cell row.
fn cell_tray(
    model: &TrayModel,
    layout: &TrayLayout,
    area: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let top = area.bottom().saturating_sub(layout.rows);
    let surface = Style::default().bg(rgb_color(inks.surface));
    for y in top..area.bottom() {
        for x in area.left()..area.right() {
            text::write_cell(buf, x, y, ' ', surface);
        }
    }

    // The cell between the two columns stays blank for the divider.
    let column = Rect {
        y: top + u16::from(model.branch.is_some()),
        width: (area.width / 2).saturating_sub(1),
        height: 1,
        ..area
    };
    cell_files(model, layout, column, inks, buf, scene);
    let column = Rect {
        x: area.x + area.width / 2,
        width: area.width - area.width / 2,
        ..column
    };
    cell_commits(model, layout.commits.clone(), column, inks, buf);
    cell_keys(model, area, inks, buf);
    let Some(branch) = &model.branch else {
        return;
    };

    let ink = |rgb| surface.fg(rgb_color(rgb));
    let mut write = |at: u16, text: &str, style| {
        text::write_str_clipped(buf, at, top, text, style, area.right());
        at.saturating_add(cell_count(text))
    };
    let mut end = write(
        area.x + 1,
        &branch.name,
        ink(inks.branch).add_modifier(Modifier::BOLD),
    );
    if let Some(upstream) = &branch.upstream {
        end = write(end + 1, &upstream.name, ink(inks.muted));
        let ahead = format!("\u{2191}{}", upstream.ahead);
        end = write(end + 1, &ahead, ink(inks.count(upstream.ahead, inks.ahead)));
        let behind = format!("\u{2193}{}", upstream.behind);
        end = write(
            end + 1,
            &behind,
            ink(inks.count(upstream.behind, inks.behind)),
        );
    }
    let note = area
        .right()
        .saturating_sub(1)
        .saturating_sub(cell_count(&branch.note));
    if !branch.note.is_empty() && note > end {
        write(note, &branch.note, ink(inks.muted));
    }
}

/// Draw the left column of the tray of `model` in cells, from the row of
/// `column` and as wide as it, over the files of `layout`'s window.
///
/// A file draws the rows its path takes while the window's rows last.
fn cell_files(
    model: &TrayModel,
    layout: &TrayLayout,
    column: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let mut row = column;
    let mut budget = layout.file_rows;
    let mut starts = Vec::new();
    for section in sections(model) {
        cell_head(section.title, &meta_spans(&section, inks), row, inks, buf);
        row.y += 1;
        for (index, file) in section.rows(&layout.files) {
            path_lines(file, layout.path_chars, text::char_width, &mut starts);
            let rows = u16::try_from(starts.len()).unwrap_or(u16::MAX).min(budget);
            budget -= rows;

            let selected = model.focused && index == model.selected;
            let lines = (&starts[..], rows);
            cell_file_row(
                file,
                (selected, section.left_out),
                lines,
                row,
                inks,
                buf,
                scene,
            );
            row.y += rows;
        }
    }
}

/// Draw the right column of the tray of `model` in cells, from the row of
/// `column` and as wide as it, a head over the window `commits` of the
/// branch's recent commits.
fn cell_commits(
    model: &TrayModel,
    commits: Range<usize>,
    column: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
) {
    let meta = recent_meta(model, &commits, inks);
    cell_head(&model.recent_title, &meta, column, inks, buf);
    let mut row = column;
    let window = model.recent.iter().enumerate().skip(commits.start);
    for (index, commit) in window.take(commits.len()) {
        row.y += 1;
        cell_commit_row(commit, index == 0, row, inks, buf);
    }
}

/// Draw the key line of the tray of `model` on the last row of `area` in
/// cells.
///
/// One pad cell leads the line, each entry is its key, one blank, and its
/// word, and two blanks part the entries. Entries drop from the end where the
/// line would pass one cell inside the row.
fn cell_keys(model: &TrayModel, area: Rect, inks: &Inks<'_>, buf: &mut Buffer) {
    let row = Rect {
        y: area.bottom().saturating_sub(1),
        height: 1,
        ..area
    };
    let surface = Style::default().bg(rgb_color(inks.surface));
    let end = row.right().saturating_sub(1);
    let mut x = row.x + 1;
    for &(key, word) in &model.keys {
        let entry = key_spans(key, word, inks);
        let width = u16::try_from(span_chars(&entry)).unwrap_or(u16::MAX);
        if x.saturating_add(width) > end {
            break;
        }
        x = write_spans(&entry, x, row, surface, buf) + 2;
    }
}

/// Draw a head of `title` and `meta` on `row` in cells.
///
/// The title draws bold after one pad cell. The meta ends one cell inside the
/// row, and draws only where a blank parts it from the title.
fn cell_head<S: AsRef<str>>(
    title: &str,
    meta: &[(S, Style)],
    row: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
) {
    let surface = Style::default().bg(rgb_color(inks.surface));
    let title = [(title, in_color(inks.text).add_modifier(Modifier::BOLD))];
    let end = write_spans(&title, row.x + 1, row, surface, buf);

    let width = u16::try_from(span_chars(meta)).unwrap_or(u16::MAX);
    let start = row.right().saturating_sub(1).saturating_sub(width);
    if start > end {
        write_spans(meta, start, row, surface, buf);
    }
}

/// Draw `file`'s rows in cells from `row` down, selected under `selected` and
/// faded toward the tray's surface under `left_out`.
///
/// `starts` holds the char each line of the path starts at, and the file
/// draws its first `rows` lines. On the first row one pad cell leads the tag,
/// one blank parts the tag from the path, and the two counts stand
/// right-aligned in four cells each, a blank between them and one pad cell
/// after. Each later row holds the Wrap Mark two cells past the path's start
/// and its line [`picker::WRAP_INDENT`] cells past it.
fn cell_file_row(
    file: &TrayFile,
    (selected, left_out): (bool, bool),
    (starts, rows): (&[usize], u16),
    row: Rect,
    inks: &Inks<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let surface = Style::default().bg(rgb_color(inks.surface));
    let base = match selected {
        true => chrome::selected_row(
            Rect {
                height: rows,
                ..row
            },
            surface,
            false,
            inks.theme,
            buf,
            scene,
        ),
        false => surface,
    };
    let colors = inks.row(file, left_out);
    let tag = match colors.tag_box {
        Some(rgb) => in_color(colors.tag).bg(rgb_color(rgb)),
        None => in_color(colors.tag),
    };
    let path_x = write_spans(&[(file.tag, tag)], row.x + 1, row, base, buf) + 1;

    let total = path_label(file).chars().count();
    let line_end = |at: usize| starts.get(at + 1).copied().unwrap_or(total);
    write_spans(
        &line_spans(file, &colors, 0..line_end(0)),
        path_x,
        row,
        base,
        buf,
    );

    let minus = row.right().saturating_sub(1 + COUNT_CHARS);
    let plus = minus.saturating_sub(1 + COUNT_CHARS);
    let counts = [
        (&file.added, plus, colors.added),
        (&file.deleted, minus, colors.deleted),
    ];
    for (count, column, rgb) in counts {
        let at = (column + COUNT_CHARS).saturating_sub(cell_count(count));
        write_spans(&[(count, in_color(rgb))], at, row, base, buf);
    }

    let mark = [("\u{21b3}", in_color(colors.wrap))];
    for (at, down) in (1..).zip(1..rows) {
        let line = Rect {
            y: row.y + down,
            ..row
        };
        write_spans(&mark, path_x + 2, line, base, buf);
        let spans = line_spans(file, &colors, starts[at]..line_end(at));
        write_spans(&spans, path_x + picker::WRAP_INDENT, line, base, buf);
    }
}

/// Draw `commit`'s row on `row` in cells, the newest commit's under `first`.
///
/// One pad cell leads the sha, and one blank parts the sha from the subject.
/// The age ends one cell inside the row, and the subject cuts to end a blank
/// short of it.
fn cell_commit_row(commit: &TrayCommit, first: bool, row: Rect, inks: &Inks<'_>, buf: &mut Buffer) {
    let surface = Style::default().bg(rgb_color(inks.surface));
    let sha = [(commit.sha.as_str(), in_color(inks.sha))];
    let subject_x = write_spans(&sha, row.x + 1, row, surface, buf) + 1;

    let age_x = row
        .right()
        .saturating_sub(1)
        .saturating_sub(cell_count(&commit.age));
    let fit = usize::from(age_x.saturating_sub(1).saturating_sub(subject_x));
    let subject = cut_spans(&subject_spans(commit, first, inks), fit, text::char_width);
    write_spans(&subject, subject_x, row, surface, buf);
    let age = [(commit.age.as_str(), in_color(inks.age))];
    write_spans(&age, age_x, row, surface, buf);
}

/// Write `spans` in cells from column `x` of `row`, each span's style over
/// `base`, and answer the column after the last span.
fn write_spans<S: AsRef<str>>(
    spans: &[(S, Style)],
    x: u16,
    row: Rect,
    base: Style,
    buf: &mut Buffer,
) -> u16 {
    let mut x = x;
    for (text, style) in spans {
        let text = text.as_ref();
        text::write_str_clipped(buf, x, row.y, text, base.patch(*style), row.right());
        x = x.saturating_add(cell_count(text));
    }
    x
}

/// The cells `text` covers.
fn cell_count(text: &str) -> u16 {
    u16::try_from(text::text_width(text)).unwrap_or(u16::MAX)
}

/// An RGB triple as a cell color.
fn rgb_color([r, g, b]: [u8; 3]) -> Color {
    Color::Rgb(r, g, b)
}

/// The style of text in `rgb`.
fn in_color(rgb: [u8; 3]) -> Style {
    Style::default().fg(rgb_color(rgb))
}

/// The chars of `spans` in all.
fn span_chars<S: AsRef<str>>(spans: &[(S, Style)]) -> usize {
    spans
        .iter()
        .map(|(text, _)| text.as_ref().chars().count())
        .sum()
}

/// The sections of `model`'s left column: the staged files, then the files
/// left out where there are any.
fn sections(model: &TrayModel) -> impl Iterator<Item = Section<'_>> {
    let (files, added, deleted) = &model.staged_meta;
    let staged = Section {
        title: STAGED_TITLE,
        meta: (files, added, deleted),
        files: &model.staged,
        first: 0,
        left_out: false,
    };
    let left_out = Section {
        title: LEFT_OUT_TITLE,
        meta: (&model.left_out_meta, "", ""),
        files: &model.left_out,
        first: model.staged.len(),
        left_out: true,
    };
    iter::once(staged).chain((!model.left_out.is_empty()).then_some(left_out))
}

/// The spans of `section`'s head meta: the file count, then a dot and each
/// line count that is not empty, one space apart.
fn meta_spans(section: &Section<'_>, inks: &Inks<'_>) -> Vec<(String, Style)> {
    let (files, added, deleted) = section.meta;
    let counts: Vec<_> = [(added, inks.added), (deleted, inks.deleted)]
        .into_iter()
        .filter(|(count, _)| !count.is_empty())
        .collect();
    let label = match counts.is_empty() {
        true => files.to_string(),
        false => format!("{files} \u{b7}"),
    };

    let mut spans = vec![(label, in_color(inks.muted))];
    for (count, rgb) in counts {
        spans.push((" ".to_string(), Style::default()));
        spans.push((count.to_string(), in_color(rgb)));
    }
    spans
}

/// The spans of `commit`'s subject, its prefix and then the rest one space on.
///
/// The newest commit's rest under `first` draws in the summary's color and
/// every older commit's in the dim color, while each prefix keeps the
/// prefix's color. A subject with no prefix is the rest alone.
fn subject_spans(commit: &TrayCommit, first: bool, inks: &Inks<'_>) -> Vec<(String, Style)> {
    let rest = in_color(match first {
        true => inks.summary,
        false => inks.dim,
    });
    let mut spans = Vec::new();
    if !commit.prefix.is_empty() {
        spans.push((commit.prefix.clone(), in_color(inks.prefix)));
        spans.push((" ".to_string(), rest));
    }
    spans.push((commit.subject.clone(), rest));
    spans
}

/// The spans of a key line entry, `key` in the key color and, one space on,
/// `word` in the muted color.
fn key_spans<'a>(key: &'a str, word: &'a str, inks: &Inks<'_>) -> [(&'a str, Style); 3] {
    [
        (key, in_color(inks.key)),
        (" ", Style::default()),
        (word, in_color(inks.muted)),
    ]
}

/// `spans` cut to `fit` columns in all, as `columns` counts a char's, ending in
/// U+2026 where any char is cut.
fn cut_spans(
    spans: &[(String, Style)],
    fit: usize,
    columns: impl Fn(char) -> usize,
) -> Vec<(String, Style)> {
    let whole: usize = spans
        .iter()
        .flat_map(|(text, _)| text.chars())
        .map(&columns)
        .sum();
    if whole <= fit {
        return spans.to_vec();
    }

    let mut kept = Vec::new();
    let mut left = Some(fit.saturating_sub(1));
    for (text, style) in spans {
        let part: String = text
            .chars()
            .take_while(|&ch| {
                left = left.and_then(|left| left.checked_sub(columns(ch)));
                left.is_some()
            })
            .collect();
        if !part.is_empty() {
            kept.push((part, *style));
        }
    }
    if fit > 0 {
        match kept.last_mut() {
            Some((text, _)) => text.push('\u{2026}'),
            None => kept.push(("\u{2026}".to_string(), spans[0].1)),
        }
    }
    kept
}

/// `file`'s path whole, its directory, stem, and suffix joined.
fn path_label(file: &TrayFile) -> String {
    format!("{}{}{}", file.dir, file.stem, file.suffix)
}

/// Break `file`'s path into the lines a file row shows it on, at `path_chars`
/// columns a first line, as `columns` counts a char's, and write the char each
/// line starts at into `starts`.
///
/// The path breaks as the finder's does. A later line holds
/// [`picker::WRAP_INDENT`] columns fewer, and a name longer than a line breaks
/// at the line's last cell.
fn path_lines(
    file: &TrayFile,
    path_chars: usize,
    columns: impl Fn(char) -> usize,
    starts: &mut Vec<usize>,
) {
    picker::label_lines(&path_label(file), true, path_chars, columns, starts);
}

/// The chars `chars` of `file`'s path as the spans a row draws them in, the
/// directory's, the stem's in bold, and the suffix's, a part outside the
/// range empty.
fn line_spans(file: &TrayFile, colors: &RowInks, chars: Range<usize>) -> [(String, Style); 3] {
    let mut at = 0;
    let mut part = |text: &str| {
        let len = text.chars().count();
        let from = chars.start.clamp(at, at + len) - at;
        let to = chars.end.clamp(at, at + len) - at;
        at += len;
        text.chars().skip(from).take(to - from).collect::<String>()
    };
    [
        (part(&file.dir), in_color(colors.dir)),
        (
            part(&file.stem),
            in_color(colors.stem).add_modifier(Modifier::BOLD),
        ),
        (part(&file.suffix), in_color(colors.suffix)),
    ]
}

/// The top of the two columns of a tray at `p` in px from the area's top,
/// under the top rule and, with a branch row, the branch row and its rule.
fn columns_top(model: &TrayModel, p: &TrayPixels) -> u32 {
    let px = |logical| p.metrics.px(logical);
    let branch_band = match model.branch {
        Some(_) => px(BRANCH_PX) + px(RULE_PX),
        None => 0,
    };
    p.top + px(RULE_PX) + branch_band
}

/// The left and right edges of the file column of the tray at `p`, in
/// physical px from the area's left, from the island's left edge to the rule
/// that parts the two columns.
fn files_column(p: &TrayPixels) -> (i64, i64) {
    let left = i64::from(p.left);
    let right = left + i64::from(p.width) / 2 - i64::from(p.metrics.px(RULE_PX));
    (left, right)
}

/// Where the parts of a pixel tray's file row stand, in sixteenths across
/// from the area's left, and how many chars its path has room for.
#[derive(Clone, Copy)]
struct RowColumns {
    tag: u16,
    tag_width: u16,
    /// Where the path starts, the gap past the tag.
    path: u16,
    /// Where the plus count ends, a count and the gap before the minus
    /// count's end.
    plus_end: u16,
    /// Where the minus count ends, the column's pad inside its right edge.
    minus_end: u16,
    /// How many chars at the Ui scale fit from the path's start to the gap
    /// before the plus count.
    chars: usize,
}

/// The parts of a file row of the pixel column between `left` and `right`
/// physical px from the area's left, its tag at the `small` scale and its
/// path and counts at the `ui` scale.
fn pixel_row_columns(m: &RowMetrics, left: i64, right: i64, [small, ui]: [u16; 2]) -> RowColumns {
    let px = |logical| i64::from(m.px(logical));
    let col = |x| u16::try_from(sixteenths(m, x)).unwrap_or(0);

    let tag = col(left + px(PAD_PX));
    let tag_width = text_run::advance_sixteenths(TAG_CHARS, small) + 2 * m.cols(TAG_PAD_PX);
    let gap = m.cols(GAP_PX);
    let count = text_run::advance_sixteenths(usize::from(COUNT_CHARS), ui);
    let minus_end = col(right - px(PAD_PX));
    let plus_end = minus_end.saturating_sub(count + gap);
    let path = tag + tag_width + gap;
    let room = plus_end.saturating_sub(count + gap).saturating_sub(path);

    RowColumns {
        tag,
        tag_width,
        path,
        plus_end,
        minus_end,
        chars: pixel_rows::chars_within(room, ui),
    }
}

/// How many chars a cell tray's file row gives its path in a column
/// `column_width` cells wide.
///
/// A pad cell, the three tag cells, and a blank lead the path, and a blank,
/// two four-cell counts with a blank between them, and a pad cell follow it.
fn cell_path_chars(column_width: u16) -> usize {
    usize::from(column_width.saturating_sub(16))
}

/// The sixteenths across nearest `x` physical px from the area's left, at the
/// cell width of `m`.
fn sixteenths(m: &RowMetrics, x: i64) -> i16 {
    let cell = i64::from(m.cell[0].max(1));
    i16::try_from((x * 16 + cell / 2).div_euclid(cell)).unwrap_or(i16::MAX)
}

/// `rgb` blended toward the editor surface of `fade` by its amount, or `rgb`
/// itself where the editor surface has no RGB color.
fn fade_toward(fade: Option<([u8; 3], f32)>, rgb: [u8; 3]) -> [u8; 3] {
    fade.map_or(rgb, |(editor, dim)| dim_rgb(rgb, editor, dim))
}

/// The branch row of `branch`, whose note counts `since_main` and dates the
/// last push at `now_epoch`.
fn tray_branch(branch: &BranchFacts, since_main: Option<usize>, now_epoch: i64) -> TrayBranch {
    let ahead = since_main.map(|since| format!("{since} ahead of main"));
    let pushed = branch
        .upstream
        .as_ref()
        .and_then(|upstream| upstream.last_push)
        .map(|time| format!("last push {}", commit_picker::age_label(now_epoch, time)));
    TrayBranch {
        name: branch.name.clone(),
        upstream: branch.upstream.as_ref().map(|upstream| TrayUpstream {
            name: format!("\u{2192} {}", upstream.name),
            ahead: upstream.ahead,
            behind: upstream.behind,
        }),
        note: [ahead, pushed]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" \u{b7} "),
    }
}

/// The tray row of `file`.
fn tray_file(file: &ContextFile) -> TrayFile {
    let (tag_scope, tag_mark) = kind_scopes(file.tag);
    let path = file.path.to_string_lossy();
    let (dir, name) = match path.rfind('/') {
        Some(slash) => path.split_at(slash + 1),
        None => ("", path.as_ref()),
    };
    let (stem, suffix, suffix_scope) = match file_tag::tagged_name(&file.path) {
        Some(tagged) => (tagged.stem, tagged.suffix, Some(tagged.tag.scope)),
        None => (name.to_string(), String::new(), None),
    };
    TrayFile {
        tag: file.tag.text(),
        tag_scope,
        tag_mark,
        dir: dir.to_string(),
        stem,
        suffix,
        suffix_scope,
        added: count('+', file.added),
        deleted: count('\u{2212}', file.deleted),
    }
}

/// The scope of a File Kind Tag's box and the scope its text takes where the
/// theme gives it no box, the pairs the changes view's File Header reads.
pub(crate) fn kind_scopes(tag: KindTag) -> (&'static str, &'static str) {
    match tag {
        KindTag::Modified => (scope::DIFF_KIND_MODIFIED, scope::DIFF_MODIFIED),
        KindTag::New => (scope::DIFF_KIND_NEW, scope::DIFF_ADDED),
        KindTag::Deleted => (scope::DIFF_KIND_DELETED, scope::DIFF_DELETED),
        KindTag::Moved => (scope::DIFF_KIND_MOVED, scope::DIFF_MOVED),
        KindTag::Untracked => (scope::DIFF_KIND_UNTRACKED, scope::DIFF_ADDED),
    }
}

/// The tray row of `commit`, aged at `now_epoch`.
fn tray_commit(commit: &RecentCommit, now_epoch: i64) -> TrayCommit {
    TrayCommit {
        sha: commit.short_sha.clone(),
        prefix: commit.prefix.clone(),
        subject: commit.subject.clone(),
        age: commit_picker::age_label(now_epoch, commit.time),
    }
}

/// The key line of a draft, an amend under `amend`, whose tray has the keys
/// under `tray`.
///
/// It names the commands that land the draft and abort it, where Tab goes,
/// the keys that stage the selected file and open its diff, the keys that
/// scroll the commits, and the command that turns the draft's kind.
fn keys_of(amend: bool, tray: bool) -> Vec<(&'static str, &'static str)> {
    let (land, turn) = match amend {
        true => ((":w :q", "amend"), (":git commit", "commit instead")),
        false => ((":w :q", "commit"), (":git amend", "amend instead")),
    };
    let tab = match tray {
        true => ("Tab", "message"),
        false => ("Tab", "files"),
    };
    vec![
        land,
        (":q!", "abort"),
        tab,
        ("s", "stage file"),
        ("Enter", "open diff"),
        ("C-d C-u", "scroll commits"),
        turn,
    ]
}

/// The spans beside the right column's head when it draws the window
/// `commits` of `model`'s recent commits.
///
/// The count since `main` reads alone while every commit draws. A longer list
/// adds the window's first and last commit, counted from one and joined by an
/// en dash, in the dim color.
fn recent_meta(model: &TrayModel, commits: &Range<usize>, inks: &Inks<'_>) -> Vec<(String, Style)> {
    if commits.len() == model.recent.len() {
        return vec![(model.recent_meta.clone(), in_color(inks.muted))];
    }

    let range = (
        format!("{}\u{2013}{}", commits.start + 1, commits.end),
        in_color(inks.dim),
    );
    match model.recent_meta.is_empty() {
        true => vec![range],
        false => vec![
            (
                format!("{} \u{b7} ", model.recent_meta),
                in_color(inks.muted),
            ),
            range,
        ],
    }
}

/// A file count, as `1 file` or `4 files`.
fn files_label(files: usize) -> String {
    match files {
        1 => "1 file".to_string(),
        files => format!("{files} files"),
    }
}

/// A line count behind `sign` with no space, as `+41`, or empty at zero so the
/// count's column stays empty.
fn count(sign: char, lines: u32) -> String {
    match lines {
        0 => String::new(),
        lines => format!("{sign}{lines}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Inks, TrayBranch, TrayCommit, TrayFile, TrayLayout, TrayLook, TrayModel, TrayPixels,
        TrayUpstream, count, cut_spans, files_label, model_of, path_lines, recent_meta, tray_file,
        tray_layout,
    };
    use crate::render::{pixel_rows::RowMetrics, text::char_width};
    use ratatui::{
        layout::Rect,
        style::{Color, Style},
    };
    use std::{iter, ops::Range};
    use stoat_state::{
        app::DEFAULT_KEYMAP,
        buffer::BufferId,
        commit_context::{
            BranchFacts, CommitContext, ContextFile, KindTag, RecentCommit, TraySelection, Upstream,
        },
        theme::{Theme, scope},
    };

    const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    /// The Small and the Ui type scales, the `ui.type.small` and `ui.type.ui`
    /// of the default config.
    const SCALES: [u16; 2] = [208, 232];

    const NOW: i64 = 1_800_000_000;

    /// The area the layout tests run over, 114 by 40 cells, whose island is
    /// 1024 px wide under the reach `[2, -1, 6, -1]`.
    const ISLAND: Rect = Rect::new(3, 5, 114, 40);

    fn file(path: &str, tag: KindTag, added: u32, deleted: u32) -> ContextFile {
        ContextFile {
            path: path.into(),
            tag,
            added,
            deleted,
        }
    }

    /// The Commit board's context at `now`: a branch two commits ahead of its
    /// upstream and pushed two hours before, four staged files, two left out,
    /// and twelve commits since `main`.
    fn board(now: i64) -> CommitContext {
        let first = RecentCommit {
            short_sha: "8711e03".to_string(),
            prefix: "feat(stoat_kit):".to_string(),
            subject: "parse and print Kit expressions".to_string(),
            time: now - 480,
        };
        let rest = (1..12).map(|n| RecentCommit {
            short_sha: format!("c{n:06}"),
            prefix: "fix:".to_string(),
            subject: "settle".to_string(),
            time: now - 3 * 86_400,
        });
        CommitContext {
            branch: Some(BranchFacts {
                name: "ermine-diffs".to_string(),
                upstream: Some(Upstream {
                    name: "origin/ermine-diffs".to_string(),
                    ahead: 2,
                    behind: 0,
                    last_push: Some(now - 7200),
                }),
            }),
            staged: vec![
                file("stoat/src/render/diff_view.rs", KindTag::Modified, 41, 18),
                file(
                    "stoat/src/render/minimap/strip.rs",
                    KindTag::Modified,
                    22,
                    9,
                ),
                file("stoat/src/render/diff_status.rs", KindTag::New, 19, 0),
                file("config.stcfg", KindTag::Modified, 4, 4),
            ],
            left_out: vec![
                file("stoat/src/theme/mod.rs", KindTag::Modified, 6, 2),
                file("docs/diff-status.md", KindTag::Untracked, 30, 0),
            ],
            recent: iter::once(first).chain(rest).collect(),
            since_main: Some(12),
        }
    }

    /// The board's context with a fifth staged file, whose 50 char path
    /// passes the room the board gives a path.
    fn wrapped() -> CommitContext {
        let mut context = board(NOW);
        context.staged.push(file(
            "stoat_tests/tests/paint/minimap_diff_status_row.rs",
            KindTag::New,
            26,
            0,
        ));
        context
    }

    fn model(context: &CommitContext) -> TrayModel {
        model_of(
            BufferId::new(1),
            context,
            TraySelection::default(),
            false,
            NOW,
            None,
        )
    }

    /// A tray file row from its tag, its two tag scopes, its path's parts, and
    /// its two counts.
    fn row(
        tag: &'static str,
        (tag_scope, tag_mark): (&'static str, &'static str),
        (dir, stem, suffix, suffix_scope): (&str, &str, &str, Option<&'static str>),
        (added, deleted): (&str, &str),
    ) -> TrayFile {
        TrayFile {
            tag,
            tag_scope,
            tag_mark,
            dir: dir.to_string(),
            stem: stem.to_string(),
            suffix: suffix.to_string(),
            suffix_scope,
            added: added.to_string(),
            deleted: deleted.to_string(),
        }
    }

    fn pixels(top: u32, columns: u32, left: i32, width: u32, metrics: RowMetrics) -> TrayPixels {
        TrayPixels {
            metrics,
            scales: SCALES,
            top,
            columns,
            left,
            width,
        }
    }

    /// The board's context reads as the board's texts, with each count empty
    /// at zero and each tag in the scopes the changes view's tags take.
    #[test]
    fn the_board_s_context_reads_as_the_board_s_texts() {
        let modified = (scope::DIFF_KIND_MODIFIED, scope::DIFF_MODIFIED);
        let rust = Some(scope::UI_TAG_RUST);
        let mut recent = vec![TrayCommit {
            sha: "8711e03".to_string(),
            prefix: "feat(stoat_kit):".to_string(),
            subject: "parse and print Kit expressions".to_string(),
            age: "8m".to_string(),
        }];
        recent.extend((1..12).map(|n| TrayCommit {
            sha: format!("c{n:06}"),
            prefix: "fix:".to_string(),
            subject: "settle".to_string(),
            age: "3d".to_string(),
        }));

        assert_eq!(
            model(&board(NOW)),
            TrayModel {
                buffer: BufferId::new(1),
                focused: false,
                selected: 0,
                branch: Some(TrayBranch {
                    name: "ermine-diffs".to_string(),
                    upstream: Some(TrayUpstream {
                        name: "\u{2192} origin/ermine-diffs".to_string(),
                        ahead: 2,
                        behind: 0,
                    }),
                    note: "12 ahead of main \u{b7} last push 2h".to_string(),
                }),
                staged: vec![
                    row(
                        "mod",
                        modified,
                        ("stoat/src/render/", "diff_view", ".rs", rust),
                        ("+41", "\u{2212}18"),
                    ),
                    row(
                        "mod",
                        modified,
                        ("stoat/src/render/minimap/", "strip", ".rs", rust),
                        ("+22", "\u{2212}9"),
                    ),
                    row(
                        "new",
                        (scope::DIFF_KIND_NEW, scope::DIFF_ADDED),
                        ("stoat/src/render/", "diff_status", ".rs", rust),
                        ("+19", ""),
                    ),
                    row(
                        "mod",
                        modified,
                        ("", "config", ".stcfg", Some(scope::UI_TAG_CONFIG)),
                        ("+4", "\u{2212}4"),
                    ),
                ],
                staged_meta: (
                    "4 files".to_string(),
                    "+86".to_string(),
                    "\u{2212}31".to_string()
                ),
                left_out: vec![
                    row(
                        "mod",
                        modified,
                        ("stoat/src/theme/", "mod", ".rs", rust),
                        ("+6", "\u{2212}2"),
                    ),
                    row(
                        "unt",
                        (scope::DIFF_KIND_UNTRACKED, scope::DIFF_ADDED),
                        ("docs/", "diff-status", ".md", Some(scope::UI_TAG_MARKDOWN)),
                        ("+30", ""),
                    ),
                ],
                left_out_meta: "2 files".to_string(),
                recent_title: "Recent on ermine-diffs".to_string(),
                recent_meta: "since main \u{b7} 12".to_string(),
                recent,
                recent_first: 0,
                keys: vec![
                    (":w :q", "commit"),
                    (":q!", "abort"),
                    ("Tab", "files"),
                    ("s", "stage file"),
                    ("Enter", "open diff"),
                    ("C-d C-u", "scroll commits"),
                    (":git amend", "amend instead"),
                ],
                pixel_rows: None,
            },
        );
    }

    /// A detached HEAD draws no branch row and heads its commits with HEAD,
    /// and an amend draft's key line offers the commit instead.
    #[test]
    fn a_detached_head_has_no_branch_row_and_an_amend_names_itself() {
        let context = CommitContext {
            branch: None,
            since_main: None,
            ..board(NOW)
        };
        let tray = model_of(
            BufferId::new(1),
            &context,
            TraySelection::default(),
            true,
            NOW,
            None,
        );

        assert_eq!(
            (tray.branch, tray.recent_title, tray.recent_meta, tray.keys),
            (
                None,
                "Recent on HEAD".to_string(),
                String::new(),
                vec![
                    (":w :q", "amend"),
                    (":q!", "abort"),
                    ("Tab", "files"),
                    ("s", "stage file"),
                    ("Enter", "open diff"),
                    ("C-d C-u", "scroll commits"),
                    (":git commit", "commit instead"),
                ],
            ),
        );
    }

    /// The board's 49 px of chrome and 164 px of columns are its 213 px. The
    /// island's foot is 40 * 18 + 6 = 726 px down, so the tray's top is 513,
    /// and (213 - 6) / 18 rounds up to 12 rows.
    ///
    /// A file row's tag starts at s16(11) = 20 and is 39 + 18 = 57 wide, so
    /// its path starts the 14 of the gap past it, at 91. The minus count ends
    /// at s16(502) = 892 and the plus count a count of 58 and a gap of 14
    /// before it, at 820, which leaves the path 820 - 72 - 91 = 657
    /// sixteenths, 45 chars at 232.
    #[test]
    fn the_board_s_tray_is_213_px_in_twelve_rows() {
        assert_eq!(
            tray_layout(
                &model(&board(NOW)),
                ISLAND,
                TrayLook::Pixels {
                    metrics: M1,
                    reach: [2, -1, 6, -1],
                    scales: SCALES,
                },
            ),
            Some(TrayLayout {
                rows: 12,
                files: 0..6,
                file_rows: 6,
                commits: 0..7,
                path_chars: 45,
                pixels: Some(pixels(513, 164, 1, 1024, M1)),
            }),
        );
    }

    /// At scale two the cell doubles with the px, so a file row's tag starts
    /// at s16(22) = 20 and its minus count ends at s16(1004) = 892, and its
    /// path keeps the board's 657 sixteenths, 45 chars.
    #[test]
    fn the_same_tray_at_scale_two_is_twice_the_px() {
        let m2 = RowMetrics {
            cell: [18, 36],
            scale: 2.0,
        };
        assert_eq!(
            tray_layout(
                &model(&board(NOW)),
                ISLAND,
                TrayLook::Pixels {
                    metrics: m2,
                    reach: [4, -2, 12, -2],
                    scales: SCALES,
                },
            ),
            Some(TrayLayout {
                rows: 12,
                files: 0..6,
                file_rows: 6,
                commits: 0..7,
                path_chars: 45,
                pixels: Some(pixels(1026, 328, 2, 2048, m2)),
            }),
        );
    }

    /// A docked pane's island stands a margin outside its area, so the tray
    /// ends at the island's foot below the area and spans the island's width.
    ///
    /// A file row's tag starts at s16(9) = 16, so its path starts at
    /// 16 + 57 + 14 = 87. The minus count ends at s16(322) = 572 and the plus
    /// count at 500, which leaves the path 500 - 72 - 87 = 341 sixteenths, 23
    /// chars at 232.
    ///
    /// The three staged paths under `stoat/src/render/`, 29, 33, and 31 chars,
    /// each break after `render/` onto a second row, so the six files take
    /// nine rows. The columns are 56 + 9 * 18 = 218 px, the tray is 49 + 218 =
    /// 267 px, and the island's foot is 46 * 18 + 12 = 840 px down, so the
    /// tray's top is 573, and (267 - 12) / 18 rounds up to 15 rows.
    #[test]
    fn a_docked_pane_s_tray_ends_at_its_island_s_foot() {
        assert_eq!(
            tray_layout(
                &model(&board(NOW)),
                Rect::new(0, 1, 74, 46),
                TrayLook::Pixels {
                    metrics: M1,
                    reach: [0, 1, 12, 1],
                    scales: SCALES,
                },
            ),
            Some(TrayLayout {
                rows: 15,
                files: 0..6,
                file_rows: 9,
                commits: 0..10,
                path_chars: 23,
                pixels: Some(pixels(573, 218, -1, 668, M1)),
            }),
        );
    }

    /// In cells a 114-cell area's left column is 56 cells, and a file row's
    /// pad cells, tag, blanks, and counts take 16 of them, which leaves its
    /// path 40 chars.
    #[test]
    fn the_cell_look_keeps_one_row_a_board_row() {
        assert_eq!(
            tray_layout(&model(&board(NOW)), ISLAND, TrayLook::Cells),
            Some(TrayLayout {
                rows: 10,
                files: 0..6,
                file_rows: 6,
                commits: 0..7,
                path_chars: 40,
                pixels: None,
            }),
        );
    }

    /// A pane with room for four file rows scrolls them to keep the selected
    /// row in view, and draws the five commits that fit. Its 114 cells leave
    /// a path 56 - 16 = 40 chars.
    #[test]
    fn a_short_pane_scrolls_its_files_and_keeps_the_commits_that_fit() {
        let short = Rect::new(0, 0, 114, 17);
        let layout = |selected| {
            let tray = TrayModel {
                selected,
                ..model(&board(NOW))
            };
            tray_layout(&tray, short, TrayLook::Cells)
        };

        assert_eq!(
            [layout(0), layout(5)],
            [
                Some(TrayLayout {
                    rows: 8,
                    files: 0..4,
                    file_rows: 4,
                    commits: 0..5,
                    path_chars: 40,
                    pixels: None,
                }),
                Some(TrayLayout {
                    rows: 8,
                    files: 2..6,
                    file_rows: 4,
                    commits: 0..5,
                    path_chars: 40,
                    pixels: None,
                }),
            ],
        );
    }

    /// The message keeps six rows, so a pane of ten rows has no room for a
    /// file row and draws no tray, and one of eleven draws a tray of five.
    /// Its 114 cells leave a path 56 - 16 = 40 chars.
    #[test]
    fn the_message_keeps_six_rows_and_a_pane_under_eleven_rows_has_no_tray() {
        let tray = model(&board(NOW));
        assert_eq!(
            [10, 11].map(|height| tray_layout(
                &tray,
                Rect::new(0, 0, 114, height),
                TrayLook::Cells
            )),
            [
                None,
                Some(TrayLayout {
                    rows: 5,
                    files: 0..1,
                    file_rows: 1,
                    commits: 0..2,
                    path_chars: 40,
                    pixels: None,
                }),
            ],
        );
    }

    /// A detached HEAD drops the branch row and its rule, and a tray with
    /// nothing left out and no commit draws one section. Both stand in the
    /// board's island, so a path keeps the board's 657 sixteenths, 45 chars.
    #[test]
    fn a_tray_with_no_branch_row_and_one_section_is_shorter() {
        let look = TrayLook::Pixels {
            metrics: M1,
            reach: [2, -1, 6, -1],
            scales: SCALES,
        };
        let detached = CommitContext {
            branch: None,
            ..board(NOW)
        };
        let staged_only = CommitContext {
            left_out: Vec::new(),
            recent: Vec::new(),
            ..board(NOW)
        };

        assert_eq!(
            [detached, staged_only].map(|context| tray_layout(&model(&context), ISLAND, look)),
            [
                Some(TrayLayout {
                    rows: 11,
                    files: 0..6,
                    file_rows: 6,
                    commits: 0..7,
                    path_chars: 45,
                    pixels: Some(pixels(536, 164, 1, 1024, M1)),
                }),
                Some(TrayLayout {
                    rows: 8,
                    files: 0..4,
                    file_rows: 4,
                    commits: 0..0,
                    path_chars: 45,
                    pixels: Some(pixels(577, 100, 1, 1024, M1)),
                }),
            ],
        );
    }

    /// A tray with no file row still draws its Staged head, so a pane with no
    /// room for the head draws no tray. Its 114 cells leave a path 56 - 16 =
    /// 40 chars.
    #[test]
    fn a_tray_with_no_file_still_needs_room_for_its_head() {
        let empty = CommitContext {
            staged: Vec::new(),
            left_out: Vec::new(),
            ..board(NOW)
        };
        let tray = model(&empty);

        assert_eq!(
            [7, 12].map(|height| tray_layout(&tray, Rect::new(0, 0, 114, height), TrayLook::Cells)),
            [
                None,
                Some(TrayLayout {
                    rows: 6,
                    files: 0..0,
                    file_rows: 0,
                    commits: 0..3,
                    path_chars: 40,
                    pixels: None,
                }),
            ],
        );
    }

    /// The fifth staged file's 50 char path passes the 45 chars a path has.
    /// Its 24 char directory stays on the first line and its 26 char name
    /// fits the 41 chars of a later line, so seven files take eight rows. The
    /// columns are 56 + 8 * 18 = 200 px, so the tray's 49 + 200 = 249 px stand
    /// 726 - 249 = 477 px down, and (249 - 6) / 18 rounds up to 14 rows. In
    /// cells the path has 40 chars and breaks the same, so the columns take
    /// 2 + 8 = 10 rows and the tray 12.
    #[test]
    fn the_board_s_wrapped_path_adds_a_row() {
        let tray = model(&wrapped());
        let look = TrayLook::Pixels {
            metrics: M1,
            reach: [2, -1, 6, -1],
            scales: SCALES,
        };

        assert_eq!(
            [
                tray_layout(&tray, ISLAND, look),
                tray_layout(&tray, ISLAND, TrayLook::Cells),
            ],
            [
                Some(TrayLayout {
                    rows: 14,
                    files: 0..7,
                    file_rows: 8,
                    commits: 0..9,
                    path_chars: 45,
                    pixels: Some(pixels(477, 200, 1, 1024, M1)),
                }),
                Some(TrayLayout {
                    rows: 12,
                    files: 0..7,
                    file_rows: 8,
                    commits: 0..9,
                    path_chars: 40,
                    pixels: None,
                }),
            ],
        );
    }

    /// A run steps one cell for each char, so a path of 38 chars keeps its line
    /// in px. In cells its 34 wide glyphs take two each, and it breaks.
    #[test]
    fn a_wide_path_wraps_by_its_chars_in_px_and_by_its_glyphs_in_cells() {
        let glyphs = |count: usize| "\u{65e5}".repeat(count);
        let mut context = board(NOW);
        context.staged.push(file(
            &format!("{}/{}.rs", glyphs(18), glyphs(16)),
            KindTag::New,
            26,
            0,
        ));
        let tray = model(&context);
        let px = TrayLook::Pixels {
            metrics: M1,
            reach: [2, -1, 6, -1],
            scales: SCALES,
        };
        let rows = |look| tray_layout(&tray, ISLAND, look).map(|layout| layout.file_rows);
        assert_eq!([rows(px), rows(TrayLook::Cells)], [Some(7), Some(8)]);
    }

    /// A 17 row pane has room for four file rows, and the window holds whole
    /// files around the selected one, the two-row fifth file counting two. An
    /// 18 row pane has room for five, but the two-row file after the fourth
    /// does not fit whole, so a window at the fourth ends there.
    #[test]
    fn the_window_holds_whole_files() {
        let layout = |height, selected| {
            let tray = TrayModel {
                selected,
                ..model(&wrapped())
            };
            tray_layout(&tray, Rect::new(0, 0, 114, height), TrayLook::Cells)
        };
        let cells = |files, file_rows, rows, commits| {
            Some(TrayLayout {
                rows,
                files,
                file_rows,
                commits,
                path_chars: 40,
                pixels: None,
            })
        };

        assert_eq!(
            [
                layout(17, 0),
                layout(17, 4),
                layout(17, 5),
                layout(17, 6),
                layout(18, 3),
            ],
            [
                cells(0..4, 4, 8, 0..5),
                cells(2..5, 4, 8, 0..5),
                cells(3..6, 4, 8, 0..5),
                cells(4..7, 4, 8, 0..5),
                cells(0..4, 4, 9, 0..6),
            ],
        );
    }

    /// At 40 cells a path has 3 chars, so the fifth file's path takes more
    /// rows than the four a 17 row pane has. Selected, it stands alone in the
    /// window and draws the four rows that fit.
    #[test]
    fn a_selected_file_taller_than_the_room_draws_the_rows_that_fit() {
        let tray = TrayModel {
            selected: 4,
            ..model(&wrapped())
        };

        assert_eq!(
            tray_layout(&tray, Rect::new(0, 0, 40, 17), TrayLook::Cells),
            Some(TrayLayout {
                rows: 8,
                files: 4..5,
                file_rows: 4,
                commits: 0..5,
                path_chars: 3,
                pixels: None,
            }),
        );
    }

    /// The right column draws from the scroll's first commit, held so its
    /// window ends at the last commit.
    #[test]
    fn a_scrolled_list_starts_at_its_scroll_and_ends_at_its_last_commit() {
        let commits = |recent_first| {
            let tray = TrayModel {
                recent_first,
                ..model(&board(NOW))
            };
            tray_layout(&tray, ISLAND, TrayLook::Cells).map(|layout| layout.commits)
        };

        assert_eq!(
            [commits(0), commits(3), commits(99)],
            [Some(0..7), Some(3..10), Some(5..12)],
        );
    }

    /// The shipped theme `name`.
    fn shipped_theme(name: &str) -> Theme {
        let config = stoat_config::parse(DEFAULT_KEYMAP)
            .0
            .expect("the shipped config parses");
        Theme::from_config(&config, name).expect("the shipped theme loads")
    }

    /// A theme that leaves the thumb's scope unset draws the thumb in the
    /// muted text color.
    #[test]
    fn a_theme_without_a_thumb_color_draws_the_thumb_muted() {
        let theme = shipped_theme("default_dark");
        let inks = Inks::of(&theme, 0.0).expect("the theme's colors are RGB");

        assert_eq!(inks.thumb, inks.muted);
    }

    /// The head reads the window's range after the count since `main` while
    /// commits stand outside the window, and the range alone for a branch
    /// that measures against no `main`.
    #[test]
    fn the_head_reads_the_range_only_while_commits_stand_outside_the_window() {
        let theme = shipped_theme("ermine_night");
        let inks = Inks::of(&theme, 0.0).expect("the theme's colors are RGB");
        let tray = model(&board(NOW));
        let bare = TrayModel {
            recent_meta: String::new(),
            ..tray.clone()
        };
        let texts = |tray: &TrayModel, commits: Range<usize>| -> Vec<String> {
            recent_meta(tray, &commits, &inks)
                .into_iter()
                .map(|(text, _)| text)
                .collect()
        };

        assert_eq!(
            [
                texts(&tray, 3..10),
                texts(&tray, 0..12),
                texts(&bare, 3..10)
            ],
            [
                vec![
                    "since main \u{b7} 12 \u{b7} ".to_string(),
                    "4\u{2013}10".to_string()
                ],
                vec!["since main \u{b7} 12".to_string()],
                vec!["4\u{2013}10".to_string()],
            ],
        );
    }

    /// The model carries the tray's selection, and holds its metrics as the
    /// cell and the scale's bits, which read back whole.
    #[test]
    fn the_model_holds_the_selection_and_its_metrics() {
        let tray = model_of(
            BufferId::new(1),
            &board(NOW),
            TraySelection {
                focused: true,
                selected: 3,
                recent_scroll: 0,
            },
            false,
            NOW,
            Some(M1),
        );
        assert_eq!(
            (tray.focused, tray.selected, tray.pixel_rows, tray.metrics()),
            (true, 3, Some(([9, 18], 1.0f32.to_bits())), Some(M1)),
        );
    }

    /// Each File Kind Tag takes the scopes the changes view's tag of its kind
    /// takes, and a name with no type tag stays whole with no suffix scope.
    #[test]
    fn each_kind_takes_its_tag_s_scopes() {
        let rows = [
            KindTag::Modified,
            KindTag::New,
            KindTag::Deleted,
            KindTag::Moved,
            KindTag::Untracked,
        ]
        .map(|tag| {
            let row = tray_file(&file("notes.txt", tag, 0, 0));
            (
                row.tag,
                row.tag_scope,
                row.tag_mark,
                row.stem,
                row.suffix_scope,
            )
        });
        let whole =
            |tag, tag_scope, tag_mark| (tag, tag_scope, tag_mark, "notes.txt".to_string(), None);

        assert_eq!(
            rows,
            [
                whole("mod", scope::DIFF_KIND_MODIFIED, scope::DIFF_MODIFIED),
                whole("new", scope::DIFF_KIND_NEW, scope::DIFF_ADDED),
                whole("del", scope::DIFF_KIND_DELETED, scope::DIFF_DELETED),
                whole("mov", scope::DIFF_KIND_MOVED, scope::DIFF_MOVED),
                whole("unt", scope::DIFF_KIND_UNTRACKED, scope::DIFF_ADDED),
            ],
        );
    }

    #[test]
    fn one_file_reads_singular_and_a_zero_count_reads_empty() {
        assert_eq!(
            [files_label(1), files_label(2), count('+', 0), count('+', 3)],
            ["1 file", "2 files", "", "+3"],
        );
    }

    /// The 29 char path fits at 29. At 28 its name moves to a second line. At
    /// 14 a later line holds ten chars, so the lines are `stoat/src/`,
    /// `render/`, `diff_view.`, and `rs`, the name broken at its line's last
    /// cell.
    #[test]
    fn a_path_breaks_after_a_slash_and_a_long_name_at_the_last_cell() {
        let path = tray_file(&file(
            "stoat/src/render/diff_view.rs",
            KindTag::Modified,
            41,
            18,
        ));
        let starts = |path_chars| {
            let mut starts = Vec::new();
            path_lines(&path, path_chars, char_width, &mut starts);
            starts
        };

        assert_eq!(
            [29, 28, 14].map(starts),
            [vec![0], vec![0, 17], vec![0, 10, 17, 27]],
        );
    }

    /// A subject that fits stays whole. One char over, it keeps a char less
    /// than its room and an ellipsis in the style of the last kept span. A
    /// room of one holds the ellipsis alone, and a room of none holds nothing.
    /// In cells a glyph that does not fit whole is cut.
    #[test]
    fn a_subject_cuts_to_its_room_ending_in_an_ellipsis() {
        let (prefix, rest) = (Style::new().fg(Color::Red), Style::new().fg(Color::Blue));
        let spans = [
            ("feat(kit):".to_string(), prefix),
            (" ".to_string(), rest),
            ("lex".to_string(), rest),
        ];
        let span = |text: &str, style| (text.to_string(), style);

        let wide = [span("\u{65e5}\u{672c}", prefix), span("b", rest)];
        assert_eq!(
            [5, 4].map(|fit| cut_spans(&wide, fit, char_width)),
            [wide.to_vec(), vec![span("\u{65e5}\u{2026}", prefix)]],
        );
        assert_eq!(
            [14, 13, 11, 1, 0].map(|fit| cut_spans(&spans, fit, |_| 1)),
            [
                spans.to_vec(),
                vec![
                    span("feat(kit):", prefix),
                    span(" ", rest),
                    span("l\u{2026}", rest),
                ],
                vec![span("feat(kit):\u{2026}", prefix)],
                vec![span("\u{2026}", prefix)],
                Vec::new(),
            ],
        );
    }
}
