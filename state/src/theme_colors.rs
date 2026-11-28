//! The color math a theme's colors pass through on the way to the screen: the
//! RGB channels of a style, blends and dims, perceived brightness, and the
//! contrast floor that keeps faint text readable.
//!
//! None of it paints a cell, so the state that resolves a color for the window
//! chrome or the minimap reads it without reaching into render.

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
pub(crate) fn palette_index(color: Color) -> Option<u8> {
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
pub(crate) fn floor_rgb(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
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
pub(crate) fn brighten_style(style: Style, bg: [u8; 3]) -> Style {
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
pub(crate) fn floor_style(style: Style, bg: [u8; 3]) -> Style {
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
pub fn ground_surface(theme: &crate::theme::Theme) -> Option<Color> {
    [
        crate::theme::scope::UI_SURFACE_GROUND,
        crate::theme::scope::UI_SURFACE_CHROME,
    ]
    .into_iter()
    .find_map(|scope| theme.try_get(scope).and_then(|s| s.bg))
}

#[cfg(test)]
mod tests {
    use super::{brighten_style, dim_rgb, floor_rgb, luma, FAINT_CONTRAST_FLOOR};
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
