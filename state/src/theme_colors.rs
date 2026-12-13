//! The color math a theme's colors pass through on the way to the screen: the
//! RGB channels of a style, blends and dims, perceived brightness, and the
//! contrast floor that keeps faint text readable. It also holds the chrome
//! colors `Stoat` caches per theme, which render resolves and paints from.
//!
//! None of it paints a cell, so the state that resolves a color for the window
//! chrome or the minimap reads it without reaching into render.

use crate::{
    diff_map::{DiffHunkStatus, MarkState},
    minimap::color_to_rgb,
    theme::Theme,
};
use ratatui::style::{Color, Style};

/// Luma distance from its field under which a faint foreground is lifted
/// toward the pole the field is furthest from.
///
/// A palette is free to put a color near a field it paints on, such as the
/// editor background, a diff row's tint, or the selection wash. Onedark's
/// comment gray sits about 0.215 from its background, so a changed comment reads
/// about as dim as the context receding behind it, and a wash in that gray hides
/// a comment it covers. The floor puts a lower bound on how far text stands off
/// its field, whatever the palette chose.
///
/// Set above the muted range it exists to catch and below the ordinary syntax
/// colors, which sit past it and so paint exactly as the theme wrote them.
pub const FAINT_CONTRAST_FLOOR: f32 = 0.30;

#[derive(Clone, Hash)]
pub struct SeverityColors {
    pub error: [u8; 3],
    pub warning: [u8; 3],
    pub info: [u8; 3],
    pub hint: [u8; 3],
}

impl SeverityColors {
    /// Blend every severity color toward `bg` by `amount` (`0.0` is identity),
    /// dimming the gutter's diagnostic marks with an unfocused pane.
    fn dim(&self, bg: [u8; 3], amount: f32) -> SeverityColors {
        SeverityColors {
            error: dim_rgb(self.error, bg, amount),
            warning: dim_rgb(self.warning, bg, amount),
            info: dim_rgb(self.info, bg, amount),
            hint: dim_rgb(self.hint, bg, amount),
        }
    }
}

/// The diff colors the gutter's hunk and state lanes use.
///
/// The four status colors resolve the way the minimap edge lane resolves them.
/// Each is `theme.get(diff.*)` under [`crate::theme::Theme::get`]'s progressive
/// scope-broadening fallback, so a theme omitting `diff.modified` or
/// `diff.moved` still yields a color that agrees with the minimap lane. The five
/// state colors resolve through [`mark_state_scope`], as the diff view's state
/// bar does.
#[derive(Clone, Copy, Hash)]
pub struct DiffMarkColors {
    pub added: [u8; 3],
    pub modified: [u8; 3],
    pub moved: [u8; 3],
    pub deleted: [u8; 3],
    pub staged: [u8; 3],
    pub unstaged: [u8; 3],
    pub approved: [u8; 3],
    pub unapproved: [u8; 3],
    pub untracked: [u8; 3],
}

impl DiffMarkColors {
    pub fn resolve(theme: &Theme) -> Self {
        use crate::theme::scope as s;
        let get = |scope| color_to_rgb(theme.get(scope).fg.unwrap_or(Color::White));
        let state = |state| get(mark_state_scope(theme, state));
        Self {
            added: get(s::DIFF_ADDED),
            modified: get(s::DIFF_MODIFIED),
            moved: get(s::DIFF_MOVED),
            deleted: get(s::DIFF_DELETED),
            staged: state(MarkState::Staged),
            unstaged: state(MarkState::Unstaged),
            approved: state(MarkState::Approved),
            unapproved: state(MarkState::Unapproved),
            untracked: state(MarkState::Untracked),
        }
    }

    pub fn for_state(&self, state: MarkState) -> [u8; 3] {
        match state {
            MarkState::Staged => self.staged,
            MarkState::Unstaged => self.unstaged,
            MarkState::Approved => self.approved,
            MarkState::Unapproved => self.unapproved,
            MarkState::Untracked => self.untracked,
        }
    }

    pub fn for_status(&self, status: DiffHunkStatus) -> [u8; 3] {
        match status {
            DiffHunkStatus::Added => self.added,
            DiffHunkStatus::Modified => self.modified,
            DiffHunkStatus::Moved => self.moved,
            DiffHunkStatus::Deleted => self.deleted,
        }
    }

    /// Blend every diff-mark color toward `bg` by `amount` (`0.0` is identity),
    /// dimming the gutter's diff marks with an unfocused pane.
    pub fn dim(&self, bg: [u8; 3], amount: f32) -> DiffMarkColors {
        DiffMarkColors {
            added: dim_rgb(self.added, bg, amount),
            modified: dim_rgb(self.modified, bg, amount),
            moved: dim_rgb(self.moved, bg, amount),
            deleted: dim_rgb(self.deleted, bg, amount),
            staged: dim_rgb(self.staged, bg, amount),
            unstaged: dim_rgb(self.unstaged, bg, amount),
            approved: dim_rgb(self.approved, bg, amount),
            unapproved: dim_rgb(self.unapproved, bg, amount),
            untracked: dim_rgb(self.untracked, bg, amount),
        }
    }
}

/// The resolved colors the rich sub-cell page gutter needs.
#[derive(Clone)]
pub struct RichGutterColors {
    pub colors: SeverityColors,
    pub diff: DiffMarkColors,
    pub number_fg: [u8; 3],
    /// The color a `line:column` label's colon and column draw in, after its
    /// line in the numbers' color.
    pub column_fg: [u8; 3],
    /// The color the cursor line's number draws in, in a gutter with a fold
    /// lane.
    pub selected_number_fg: [u8; 3],
    /// The color a fold lane's arrows draw in.
    pub fold_fg: [u8; 3],
    /// The color the mark of a line that a sort wrote draws in.
    pub moved_fg: [u8; 3],
    /// The color the mark of a line that a `set` would write draws in.
    pub written_fg: [u8; 3],
    pub separator: [u8; 3],
    pub bg: [u8; 3],
    /// The scale the line numbers draw at, the theme's
    /// [`TypeRole::Small`](crate::theme::TypeRole::Small) size. The gutter's width follows it, so
    /// the layout reads it too.
    pub number_scale: u16,
}

impl RichGutterColors {
    /// Blend every foreground color toward the gutter background by `amount`
    /// (`0.0` is identity), dimming a pooled page's gutter for an unfocused pane.
    pub fn dim(&self, amount: f32) -> RichGutterColors {
        RichGutterColors {
            colors: self.colors.dim(self.bg, amount),
            diff: self.diff.dim(self.bg, amount),
            number_fg: dim_rgb(self.number_fg, self.bg, amount),
            column_fg: dim_rgb(self.column_fg, self.bg, amount),
            selected_number_fg: dim_rgb(self.selected_number_fg, self.bg, amount),
            fold_fg: dim_rgb(self.fold_fg, self.bg, amount),
            moved_fg: dim_rgb(self.moved_fg, self.bg, amount),
            written_fg: dim_rgb(self.written_fg, self.bg, amount),
            separator: dim_rgb(self.separator, self.bg, amount),
            bg: self.bg,
            number_scale: self.number_scale,
        }
    }
}

/// The theme colors the editor chrome paints from, resolved once per theme.
///
/// Every field costs a walk over progressively broadening scopes, and the
/// gutter alone asks about thirty of those questions. They are all pure
/// functions of the theme, so a frame that did not change it can read the
/// previous answers.
///
/// Pane-local shading is not baked in. An unfocused pane dims these toward
/// [`Self::gutter_bg`] at paint time, since the dim varies per pane while the
/// colors do not.
pub struct ResolvedChrome {
    /// `None` when a gutter color is not RGB, which drops the pane to the
    /// fallback glyph gutter rather than mixing the two.
    pub rich_gutter: Option<RichGutterColors>,
    /// `None` when a diagnostic color is missing or not RGB.
    pub severity: Option<SeverityColors>,
    pub diff_marks: DiffMarkColors,
    /// Background the rich gutter fills, and what its foregrounds dim toward.
    pub gutter_bg: Option<[u8; 3]>,
    /// The Blame Column's colors. `None` when the theme holds no RGB surface,
    /// and then a blamed pane shows no column.
    pub blame: Option<BlameColors>,
    /// The fill behind the focused plain editor's cursor line, or `None` when
    /// the theme gives `ui.cursorline` no background and the line takes none.
    pub cursor_line: Option<Color>,
    /// The fill behind the cursor line of an editor that shows a data file,
    /// from `ui.cursorline.data`, or from `ui.cursorline` where the theme
    /// leaves that unset.
    ///
    /// See also:
    /// - [`EditorState::data_chrome`] for which editors take it.
    ///
    /// [`EditorState::data_chrome`]: crate::editor_state::EditorState::data_chrome
    pub data_cursor_line: Option<Color>,
}

/// The colors the Blame Column draws in, resolved once per theme.
#[derive(Clone)]
pub struct BlameColors {
    pub surface: [u8; 3],
    /// The bar and the short sha of a run, by its commit's age bucket, oldest
    /// first.
    pub ages: [[u8; 3]; 4],
    /// The line over the first row of each run past the file's first line.
    pub divider: [u8; 3],
    pub author: [u8; 3],
    pub date: [u8; 3],
    /// The bar and the label of an uncommitted run.
    pub uncommitted: [u8; 3],
    /// The bar and the short sha of a run of the selected commit.
    pub selected: [u8; 3],
    /// The surface beside the lines of the selected commit.
    pub selected_surface: [u8; 3],
    pub selected_author: [u8; 3],
    pub selected_date: [u8; 3],
    /// The glyph size of a run's label, in 256ths of a cell.
    pub scale: u16,
}

impl BlameColors {
    /// These colors blended toward `bg` by `amount`, as an unfocused pane
    /// fades its gutter. The scale stays.
    pub fn dim(&self, bg: [u8; 3], amount: f32) -> BlameColors {
        let dim = |color: [u8; 3]| dim_rgb(color, bg, amount);
        BlameColors {
            surface: dim(self.surface),
            ages: self.ages.map(dim),
            divider: dim(self.divider),
            author: dim(self.author),
            date: dim(self.date),
            uncommitted: dim(self.uncommitted),
            selected: dim(self.selected),
            selected_surface: dim(self.selected_surface),
            selected_author: dim(self.selected_author),
            selected_date: dim(self.selected_date),
            scale: self.scale,
        }
    }
}

pub fn style_rgb(color: Option<Color>) -> Option<[u8; 3]> {
    match color {
        Some(Color::Rgb(r, g, b)) => Some([r, g, b]),
        _ => None,
    }
}

/// The entry of the terminal's palette that `color` names, or `None` for an
/// RGB color and the default.
///
/// The 8 named colors are entries 0 to 7 and their light forms 8 to 15, as
/// SGR 30 to 37 and 90 to 97 name them, and an indexed color is its index. A
/// program's output names its colors so, and only the terminal holds the RGB
/// of each entry.
pub fn palette_index(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Indexed(index) => index,
        Color::Reset | Color::Rgb(..) => return None,
    })
}

/// Mix `percent` of `toward` into `color`.
pub fn blend(color: [u8; 3], toward: [u8; 3], percent: u16) -> [u8; 3] {
    let mix = |a: u8, b: u8| {
        let a = u16::from(a) * (100 - percent);
        let b = u16::from(b) * percent;
        ((a + b) / 100) as u8
    };
    [
        mix(color[0], toward[0]),
        mix(color[1], toward[1]),
        mix(color[2], toward[2]),
    ]
}

/// Blend `fg` toward `bg` by `amount`, where `0.0` returns `fg` unchanged and
/// `1.0` returns `bg`.
///
/// Dims an unfocused pane's colors toward the theme background by a configurable
/// fraction. `amount` is clamped to `0.0..=1.0`.
pub fn dim_rgb(fg: [u8; 3], bg: [u8; 3], amount: f32) -> [u8; 3] {
    let amount = amount.clamp(0.0, 1.0);
    let blend = |f: u8, b: u8| (f as f32 * (1.0 - amount) + b as f32 * amount).round() as u8;
    [
        blend(fg[0], bg[0]),
        blend(fg[1], bg[1]),
        blend(fg[2], bg[2]),
    ]
}

/// Perceived brightness of `rgb`, from black at `0.0` to white at `1.0`.
///
/// Rec.601 weights, which read green as most of the brightness and blue as
/// least. The distance between two of these answers how far apart a foreground
/// and a background read, which a channel-wise difference does not: a saturated
/// blue and the background can differ in every channel and still both look dark.
pub fn luma(rgb: [u8; 3]) -> f32 {
    (0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32) / 255.0
}

/// Lift `fg` away from `bg` when it sits too close to read.
///
/// A foreground already [`FAINT_CONTRAST_FLOOR`] or further from the background
/// comes back untouched, which is every ordinary syntax color. A closer one
/// blends toward the pole its background is furthest from, white on a dark
/// field and black on a light one, by the share of the floor it falls short.
/// The blend is proportional, so a barely-faint color moves barely and one
/// painted in the background color itself goes the whole way.
pub(crate) fn brighten_rgb(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    let distance = (luma(fg) - luma(bg)).abs();
    if distance >= FAINT_CONTRAST_FLOOR {
        return fg;
    }

    let pole = match luma(bg) < 0.5 {
        true => [255, 255, 255],
        false => [0, 0, 0],
    };
    let share = (FAINT_CONTRAST_FLOOR - distance) / FAINT_CONTRAST_FLOOR;
    dim_rgb(fg, pole, share)
}

/// Lift `fg` to [`FAINT_CONTRAST_FLOOR`] off `bg` when it sits closer than that.
///
/// A foreground at the floor or further comes back untouched. A closer one
/// blends toward the pole [`brighten_rgb`] picks until it stands the floor off
/// the background, so every faint color lands at the same brightness.
///
/// A wash over text takes this form and not [`brighten_rgb`], because a wash
/// must not reorder the brightness of the text it covers. The proportional lift
/// moves a fainter color further, so the text that receded most lands brightest.
pub fn floor_rgb(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    let (fg_luma, bg_luma) = (luma(fg), luma(bg));
    if (fg_luma - bg_luma).abs() >= FAINT_CONTRAST_FLOOR {
        return fg;
    }

    let (pole, target) = match bg_luma < 0.5 {
        true => ([255, 255, 255], bg_luma + FAINT_CONTRAST_FLOOR),
        false => ([0, 0, 0], bg_luma - FAINT_CONTRAST_FLOOR),
    };
    // Luma is linear in the blend, so this fraction of the way to the pole puts
    // the result's luma on the target.
    dim_rgb(fg, pole, (target - fg_luma) / (luma(pole) - fg_luma))
}

/// Lift `style`'s foreground away from `bg` when it sits too close to read, per
/// [`brighten_rgb`].
///
/// A non-RGB foreground has no channels to measure, so it comes back unchanged
/// the way it does from every other blend here.
pub fn brighten_style(style: Style, bg: [u8; 3]) -> Style {
    let Some(fg) = style_rgb(style.fg) else {
        return style;
    };
    let [r, g, b] = brighten_rgb(fg, bg);
    style.fg(Color::Rgb(r, g, b))
}

/// Lift `style`'s foreground to the floor off `bg` when it sits closer, per
/// [`floor_rgb`].
///
/// A non-RGB foreground has no channels to measure, so it comes back unchanged.
pub fn floor_style(style: Style, bg: [u8; 3]) -> Style {
    let Some(fg) = style_rgb(style.fg) else {
        return style;
    };
    let [r, g, b] = floor_rgb(fg, bg);
    style.fg(Color::Rgb(r, g, b))
}

/// The background the theme gives the window ground, or `None` for a theme
/// that sets no ground apart from the panes.
///
/// The ground is `ui.surface.ground`. A theme that sets only
/// `ui.surface.chrome` grounds the window on the chrome, so one color serves
/// as both its ground and the ink of its chips.
pub fn ground_surface(theme: &Theme) -> Option<Color> {
    [
        crate::theme::scope::UI_SURFACE_GROUND,
        crate::theme::scope::UI_SURFACE_CHROME,
    ]
    .into_iter()
    .find_map(|scope| theme.try_get(scope).and_then(|s| s.bg))
}

/// The theme scope a row's state bar paints in for `state`.
///
/// A theme that styles neither `diff.approved` nor a scope above it paints an
/// approved row in `diff.staged`. An unapproved row takes `diff.unstaged` by
/// the same rule. A theme that sets only the staged scopes thus keeps two
/// distinct state colors under a review, and the diff view keeps its rich
/// gutter.
///
/// An untracked row takes `diff.unstaged` in a theme that sets no
/// `diff.untracked`, as git's own status colors read an untracked file as
/// they read an unstaged change.
pub fn mark_state_scope(theme: &Theme, state: MarkState) -> &'static str {
    use crate::theme::scope as s;
    let (scope, fallback) = match state {
        MarkState::Staged => return s::DIFF_STAGED,
        MarkState::Unstaged => return s::DIFF_UNSTAGED,
        MarkState::Approved => (s::DIFF_APPROVED, s::DIFF_STAGED),
        MarkState::Unapproved => (s::DIFF_UNAPPROVED, s::DIFF_UNSTAGED),
        MarkState::Untracked => (s::DIFF_UNTRACKED, s::DIFF_UNSTAGED),
    };
    match theme.try_get(scope) {
        Some(_) => scope,
        None => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::{FAINT_CONTRAST_FLOOR, brighten_style, dim_rgb, floor_rgb, luma};
    use ratatui::style::{Color, Style};

    #[test]
    fn dim_rgb_blends_between_fg_and_bg() {
        let fg = [200, 100, 40];
        assert_eq!(dim_rgb(fg, [0, 0, 0], 0.0), fg, "amount 0 keeps fg");
        assert_eq!(
            dim_rgb(fg, [0, 0, 0], 1.0),
            [0, 0, 0],
            "amount 1 reaches bg"
        );
        assert_eq!(
            dim_rgb(fg, [50, 50, 50], 0.5),
            [125, 75, 45],
            "midpoint blend"
        );
        assert_eq!(
            dim_rgb(fg, [0, 0, 0], 2.0),
            [0, 0, 0],
            "amount clamps above 1"
        );
    }

    /// The weights are what make this a brightness rather than an average, so
    /// the three primaries at full strength must land far apart.
    #[test]
    fn luma_weighs_green_over_red_over_blue() {
        assert_eq!((luma([0, 0, 0]), luma([255, 255, 255])), (0.0, 1.0));
        assert!(
            luma([0, 255, 0]) > luma([255, 0, 0]) && luma([255, 0, 0]) > luma([0, 0, 255]),
            "green reads brightest and blue darkest at equal strength",
        );
        assert!(
            (luma([128, 128, 128]) - 128.0 / 255.0).abs() < 1e-6,
            "a gray reads at its own level, since the weights sum to one",
        );
    }

    /// A light field sits nearer white, so a foreground in its own color lifts
    /// the whole way to the other pole.
    #[test]
    fn a_light_wash_lifts_a_faint_foreground_toward_black() {
        let faint = Style::default().fg(Color::Rgb(0xe5, 0xe5, 0xe6));
        assert_eq!(
            brighten_style(faint, [0xe5, 0xe5, 0xe6]).fg,
            Some(Color::Rgb(0, 0, 0)),
        );
    }

    /// Every faint gray under a dark wash lands on the floor above it, so text
    /// that receded further never reads brighter under the wash.
    #[test]
    fn a_dark_wash_lifts_every_faint_foreground_to_the_floor() {
        let wash = [0x2a, 0x3c, 0x5a];
        let gray = |distance: f32| [((luma(wash) + distance) * 255.0).round() as u8; 3];
        let lift = |fg| hundredths(luma(floor_rgb(fg, wash)) - luma(wash));

        assert_eq!(
            [0.25, 0.10, 0.0].map(|distance| lift(gray(distance))),
            [hundredths(FAINT_CONTRAST_FLOOR); 3],
            "each faint gray lands on the floor above the wash",
        );
        assert_eq!(
            floor_rgb(gray(0.35), wash),
            gray(0.35),
            "a gray past the floor keeps its color",
        );
    }

    /// A light field sits nearer white, so a foreground in its own color drops
    /// to the floor below it.
    #[test]
    fn a_light_wash_drops_a_faint_foreground_to_the_floor_below() {
        let wash = [0xe5, 0xe5, 0xe6];
        assert_eq!(
            hundredths(luma(wash) - luma(floor_rgb(wash, wash))),
            hundredths(FAINT_CONTRAST_FLOOR),
        );
    }

    /// `x` in hundredths, so a luma check holds to 0.005 and prints the values
    /// it compares.
    fn hundredths(x: f32) -> i32 {
        (x * 100.0).round() as i32
    }
}
