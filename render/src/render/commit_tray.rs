//! The Commit Context tray at the foot of a commit message, laid out as data.
//!
//! A reader writing a commit message wants the commit's files, what it leaves
//! behind, and where the branch stands in view under the message. The tray's
//! texts and its geometry are computed here as data from the draft's context,
//! so the paint, the pool region, and the tests all read one answer.

use crate::render::{
    paint::{dim_rgb, style_rgb},
    picker,
    pixel_rows::{self, PixelBar, Placer, RowMetrics},
    text, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::ops::Range;
use stoat_state::{
    buffer::BufferId,
    commit_context::{
        BranchFacts, CommitContext, ContextFile, KindTag, RecentCommit, TraySelection,
    },
    commit_picker, file_tag,
    theme::{scope, Theme, TypeRole},
    workspace::Workspace,
};
use stoat_widgets::{
    bar::Bar,
    text_run::{self, TextRun},
    ApcScene,
};
use stoatty_protocol::command::panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT};

/// The cell rows the message keeps under the tray whatever the tray wants.
pub const MIN_MESSAGE_ROWS: u16 = 6;

/// The most commit rows the tray draws, the board's six of twelve.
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

/// The key line under a commit draft.
const COMMIT_KEYS: [(&str, &str); 3] = [
    (":w :q", "commit"),
    (":q!", "abort"),
    (":git amend", "amend instead"),
];

/// The key line under an amend draft.
const AMEND_KEYS: [(&str, &str); 3] = [
    (":w :q", "amend"),
    (":q!", "abort"),
    (":git commit", "commit instead"),
];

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
    /// then left.
    Pixels {
        metrics: RowMetrics,
        reach: [i32; 4],
    },
}

/// Where the tray stands in physical px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrayPixels {
    pub metrics: RowMetrics,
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
    /// The file rows that draw, a window over the staged rows followed by the
    /// left-out rows that holds the selected row.
    pub files: Range<usize>,
    /// How many commit rows draw.
    pub commits: usize,
    /// The tray in px, or `None` in cells.
    pub pixels: Option<TrayPixels>,
}

/// The colors the tray draws in, faded toward the editor surface with the
/// pane.
struct Inks {
    surface: [u8; 3],
    rule: [u8; 3],
    muted: [u8; 3],
    branch: [u8; 3],
    ahead: [u8; 3],
    behind: [u8; 3],
}

impl Inks {
    /// The tray's colors under `theme`, blended toward the editor surface by
    /// `dim`, or `None` for a theme whose text or surface has no RGB color.
    ///
    /// A scope with no RGB foreground takes the text's color.
    fn of(theme: &Theme, dim: f32) -> Option<Inks> {
        let fg = |name| style_rgb(theme.try_get(name).and_then(|style| style.fg));
        let bg = |name| style_rgb(theme.try_get(name).and_then(|style| style.bg));
        let text = fg(scope::UI_TEXT)?;
        let editor = bg(scope::UI_BACKGROUND);
        let surface = bg(scope::UI_COMMIT_TRAY).or(editor)?;
        let fade = |rgb| editor.map_or(rgb, |editor| dim_rgb(rgb, editor, dim));
        let ink = |name| fade(fg(name).unwrap_or(text));
        let rule = fg(scope::UI_DIVIDER)
            .or_else(|| fg(scope::UI_BORDER_INACTIVE))
            .unwrap_or(text);
        Some(Inks {
            surface: fade(surface),
            rule: fade(rule),
            muted: ink(scope::UI_TEXT_MUTED),
            branch: ink(scope::UI_COMMIT_TRAY_BRANCH),
            ahead: ink(scope::UI_BADGE_COMPLETE),
            behind: ink(scope::UI_BADGE_ACTIVE),
        })
    }

    /// The ink of an ahead or behind count, `ink` but muted at zero.
    fn count(&self, count: usize, ink: [u8; 3]) -> [u8; 3] {
        match count {
            0 => self.muted,
            _ => ink,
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
        keys: match amend {
            true => AMEND_KEYS.to_vec(),
            false => COMMIT_KEYS.to_vec(),
        },
        pixel_rows: pixel_rows.map(|metrics| (metrics.cell, metrics.scale.to_bits())),
    }
}

/// The tray's layout over `area`, the pane's text area, or `None` for a pane
/// too short for it, whose message keeps every row.
///
/// The tray takes at most half the area and leaves the message
/// [`MIN_MESSAGE_ROWS`] rows. Its left column scrolls to keep the selected file
/// row in view, and its right column draws the commits that fit, at most
/// [`RECENT_ROWS`].
pub fn tray_layout(model: &TrayModel, area: Rect, look: TrayLook) -> Option<TrayLayout> {
    // Every board row is a cell row in cells, so one computation serves both
    // looks over the sizes of the tray's parts.
    let (cell, rule, branch, head, pad, key, below) = match look {
        TrayLook::Cells => (1, 0, 1, 1, 0, 1, 0),
        TrayLook::Pixels { metrics, reach } => {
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

    let shown = files.min(usize::try_from(fit).unwrap_or(0));
    let commits = want.min(usize::try_from((room - section).div_euclid(cell)).unwrap_or(0));
    let columns = (fixed + shown as i64 * cell).max(section + commits as i64 * cell);
    let total = chrome + columns;
    let rows = (total - below + cell - 1).div_euclid(cell).max(1);
    let start = picker::window_start(model.selected, shown).min(files - shown);

    let pixels = match look {
        TrayLook::Cells => None,
        TrayLook::Pixels { metrics, reach } => Some(TrayPixels {
            metrics,
            top: u32::try_from(i64::from(area.height) * cell + below - total).unwrap_or(0),
            columns: u32::try_from(columns).unwrap_or(0),
            left: -reach[3],
            width: u32::try_from(
                i64::from(area.width) * i64::from(metrics.cell[0])
                    + i64::from(reach[1])
                    + i64::from(reach[3]),
            )
            .unwrap_or(0),
        }),
    };
    Some(TrayLayout {
        rows: u16::try_from(rows).unwrap_or(u16::MAX),
        files: start..start + shown,
        commits,
        pixels,
    })
}

/// Draw the tray of `model` at the foot of `area`, the pane's content area, as
/// `layout` places it.
///
/// In px the tray writes no cell. Its surface is one bar from its top rule to
/// the island's foot, rounded at its bottom corners by `radius`, with its rules
/// and its branch row over it, each faded toward the editor surface by `dim`
/// as the pane's cells fade. In cells the tray's rows blank to its surface and
/// each board row takes one cell row, which the pane's own fade then covers.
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
        },
        // The pane fades its cells after the tray paints them, so the cells
        // take the theme's colors and fade once with the rest.
        None => {
            let Some(inks) = Inks::of(theme, 0.0) else {
                return;
            };
            cell_tray(model, layout.rows, area, &inks, buf);
        },
    }
}

/// Draw the tray of `model` in px at `p` over `area`, its surface rounded by
/// `radius` and its branch row's runs at `scale`.
fn pixel_tray(
    model: &TrayModel,
    p: TrayPixels,
    area: Rect,
    inks: &Inks,
    (radius, scale): (u8, u16),
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = p.metrics;
    let px = |logical| m.px(logical);
    let cell = i64::from(m.cell[0].max(1));
    let s16 = |x: i64| i16::try_from((x * 16 + cell / 2).div_euclid(cell)).unwrap_or(i16::MAX);
    let (x0, x1) = (i64::from(p.left), i64::from(p.left) + i64::from(p.width));
    let (left, right) = (s16(x0), s16(x1));
    let width = u16::try_from(i32::from(right) - i32::from(left)).unwrap_or(0);

    let branch_band = match model.branch {
        Some(_) => px(BRANCH_PX) + px(RULE_PX),
        None => 0,
    };
    let columns_top = p.top + px(RULE_PX) + branch_band;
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
    };
    pixel_rows::bar(&mut placer, &m, area, &split, buf, scene);

    if let Some(branch) = &model.branch {
        let middle = px(BRANCH_PX).saturating_sub(u32::from(m.cell[1])) / 2;
        let line = placer.line(&m, area, p.top + px(RULE_PX) + middle, scene);
        let gap = i32::from(m.cols(8));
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
            i32::from(s16(x0 + i64::from(px(10)))),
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
        let note_end = i32::from(s16(x1 - i64::from(px(10))));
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

/// Draw the tray of `model` in the last `rows` cell rows of `area`, each board
/// row one cell row.
fn cell_tray(model: &TrayModel, rows: u16, area: Rect, inks: &Inks, buf: &mut Buffer) {
    let top = area.bottom().saturating_sub(rows);
    let surface = Style::default().bg(rgb_color(inks.surface));
    for y in top..area.bottom() {
        for x in area.left()..area.right() {
            text::write_cell(buf, x, y, ' ', surface);
        }
    }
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

/// The cells `text` covers, one a char.
fn cell_count(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}

/// An RGB triple as a cell color.
fn rgb_color([r, g, b]: [u8; 3]) -> Color {
    Color::Rgb(r, g, b)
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
fn kind_scopes(tag: KindTag) -> (&'static str, &'static str) {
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
        count, files_label, model_of, tray_file, tray_layout, TrayBranch, TrayCommit, TrayFile,
        TrayLayout, TrayLook, TrayModel, TrayPixels, TrayUpstream,
    };
    use crate::render::pixel_rows::RowMetrics;
    use ratatui::layout::Rect;
    use std::iter;
    use stoat_state::{
        buffer::BufferId,
        commit_context::{
            BranchFacts, CommitContext, ContextFile, KindTag, RecentCommit, TraySelection, Upstream,
        },
        theme::scope,
    };

    const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    const NOW: i64 = 1_800_000_000;

    /// The board's island, the Largest float's body.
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
                keys: vec![
                    (":w :q", "commit"),
                    (":q!", "abort"),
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
                    (":git commit", "commit instead"),
                ],
            ),
        );
    }

    /// The board's 49 px of chrome and 164 px of columns are its 213 px. The
    /// island's foot is 40 * 18 + 6 = 726 px down, so the tray's top is 513,
    /// and (213 - 6) / 18 rounds up to 12 rows.
    #[test]
    fn the_board_s_tray_is_213_px_in_twelve_rows() {
        assert_eq!(
            tray_layout(
                &model(&board(NOW)),
                ISLAND,
                TrayLook::Pixels {
                    metrics: M1,
                    reach: [2, -1, 6, -1],
                },
            ),
            Some(TrayLayout {
                rows: 12,
                files: 0..6,
                commits: 6,
                pixels: Some(pixels(513, 164, 1, 1024, M1)),
            }),
        );
    }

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
                },
            ),
            Some(TrayLayout {
                rows: 12,
                files: 0..6,
                commits: 6,
                pixels: Some(pixels(1026, 328, 2, 2048, m2)),
            }),
        );
    }

    /// A docked pane's island stands a margin outside its area, so the tray
    /// ends at the island's foot below the area and spans the island's width.
    #[test]
    fn a_docked_pane_s_tray_ends_at_its_island_s_foot() {
        assert_eq!(
            tray_layout(
                &model(&board(NOW)),
                Rect::new(0, 1, 74, 46),
                TrayLook::Pixels {
                    metrics: M1,
                    reach: [0, 1, 12, 1],
                },
            ),
            Some(TrayLayout {
                rows: 12,
                files: 0..6,
                commits: 6,
                pixels: Some(pixels(627, 164, -1, 668, M1)),
            }),
        );
    }

    #[test]
    fn the_cell_look_keeps_one_row_a_board_row() {
        assert_eq!(
            tray_layout(&model(&board(NOW)), ISLAND, TrayLook::Cells),
            Some(TrayLayout {
                rows: 10,
                files: 0..6,
                commits: 6,
                pixels: None,
            }),
        );
    }

    /// A pane with room for four file rows scrolls them to keep the selected
    /// row in view, and draws the five commits that fit.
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
                    commits: 5,
                    pixels: None,
                }),
                Some(TrayLayout {
                    rows: 8,
                    files: 2..6,
                    commits: 5,
                    pixels: None,
                }),
            ],
        );
    }

    /// The message keeps six rows, so a pane of ten rows has no room for a
    /// file row and draws no tray, and one of eleven draws a tray of five.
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
                    commits: 2,
                    pixels: None,
                }),
            ],
        );
    }

    /// A detached HEAD drops the branch row and its rule, and a tray with
    /// nothing left out and no commit draws one section.
    #[test]
    fn a_tray_with_no_branch_row_and_one_section_is_shorter() {
        let look = TrayLook::Pixels {
            metrics: M1,
            reach: [2, -1, 6, -1],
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
                    commits: 6,
                    pixels: Some(pixels(536, 164, 1, 1024, M1)),
                }),
                Some(TrayLayout {
                    rows: 8,
                    files: 0..4,
                    commits: 0,
                    pixels: Some(pixels(577, 100, 1, 1024, M1)),
                }),
            ],
        );
    }

    /// A tray with no file row still draws its Staged head, so a pane with no
    /// room for the head draws no tray.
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
                    commits: 3,
                    pixels: None,
                }),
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
}
