//! One truecolor dark palette, degrading to 16 ANSI colors and then to none.
//!
//! Emerald on near-black. Emerald owns the chrome, so the data cells keep hue
//! as their type signal rather than competing with it.

use std::env;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColorSupport {
    None,
    Ansi16,
    #[default]
    TrueColor,
}

/// True when the environment forbids colour outright.
///
/// Following the `NO_COLOR` convention. Kept separate from
/// [`detect_color_support`] because a refusal has to outrank every other reason
/// to turn colour on or off.
pub fn color_forbidden() -> bool {
    env::var_os("NO_COLOR").is_some()
}

/// Reads `NO_COLOR`, `COLORTERM` and `TERM` to decide how much colour the
/// terminal can render.
pub fn detect_color_support() -> ColorSupport {
    if color_forbidden() {
        return ColorSupport::None;
    }
    let term = env::var("TERM").unwrap_or_default();
    if term == "dumb" {
        return ColorSupport::None;
    }
    let colorterm = env::var("COLORTERM").unwrap_or_default();
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        return ColorSupport::TrueColor;
    }
    if term.contains("256color") || term.contains("direct") {
        return ColorSupport::TrueColor;
    }
    ColorSupport::Ansi16
}

/// One palette slot: a 24-bit value plus the nearest of the 16 ANSI colours.
///
/// A single [`Theme`] drives both paths without the terminal library leaking
/// into `cells-core`. `ansi` uses the standard order: 0 black, 1 red, 2 green,
/// 3 yellow, 4 blue, 5 magenta, 6 cyan, 7 light grey, 8 dark grey, then the
/// bright variants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ink {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub ansi: u8,
}

// ANSI slots: 0 black, 1 red, 2 green, 3 yellow, 4 blue, 5 magenta, 6 cyan,
// 7 light grey, 8 dark grey, 9-15 the bright variants of 1-7.
const BLACK: u8 = 0;
const RED: u8 = 1;
const GREEN: u8 = 2;
const YELLOW: u8 = 3;
const BLUE: u8 = 4;
const MAGENTA: u8 = 5;
const CYAN: u8 = 6;
const GREY_LIGHT: u8 = 7;
const GREY_DARK: u8 = 8;
const GREEN_BRIGHT: u8 = 10;
const WHITE: u8 = 15;

const fn ink(rgb: u32, ansi: u8) -> Ink {
    Ink {
        r: ((rgb >> 16) & 0xFF) as u8,
        g: ((rgb >> 8) & 0xFF) as u8,
        b: (rgb & 0xFF) as u8,
        ansi,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub support: ColorSupport,

    pub background: Ink,
    /// Chrome panels.
    pub surface: Ink,
    /// Alternate row band.
    pub zebra: Ink,
    /// Thin vertical column separators.
    pub rule: Ink,
    pub border: Ink,

    pub text: Ink,
    /// Empty cells, secondary chrome.
    pub text_dim: Ink,
    pub text_faint: Ink,

    /// Section titles and the active cell.
    pub accent: Ink,
    /// Foreground on top of accent.
    pub accent_text: Ink,
    pub header_bg: Ink,
    pub header_fg: Ink,
    pub gutter_fg: Ink,
    pub gutter_active_fg: Ink,
    pub gutter_active_bg: Ink,

    pub number: Ink,
    pub path: Ink,
    /// Key column of metadata sections.
    pub key: Ink,
    pub match_bg: Ink,
    pub match_fg: Ink,
    pub cursor_row_bg: Ink,
    pub cursor_col_bg: Ink,
    /// A selected block, drawn over the heat rather than under it.
    pub selection_bg: Ink,
    pub warn: Ink,

    pub heat_cold: Ink,
    pub heat_mid: Ink,
    pub heat_hot: Ink,
}

pub fn default_theme(support: ColorSupport) -> Theme {
    Theme {
        support,

        // Listed in luminance order. The five levels have to stay apart from
        // each other, because a cell can be plain, zebra-banded, under the
        // cursor column or on the cursor row, and each of those has to be
        // recognisable at a glance without flickering across zebra bands.
        surface: ink(0x0006_0908, BLACK),
        background: ink(0x000A_0F0D, BLACK),
        zebra: ink(0x000E_1512, BLACK),
        cursor_col_bg: ink(0x0013_1D19, BLACK),
        cursor_row_bg: ink(0x0018_2520, BLACK),
        header_bg: ink(0x0012_241C, BLACK),
        rule: ink(0x001E_2A24, GREY_DARK),
        border: ink(0x002A_3A32, GREY_DARK),
        // Lighter than anything on the heat ramp and flatter than all of it,
        // because a selected block replaces the heat and has to read as one
        // region rather than as more of it. Blue in the 16-colour build because
        // it is the only dark slot not shared with dimmed text or data hues.
        selection_bg: ink(0x002A_4740, BLUE),

        text: if support == ColorSupport::None {
            ink(0x00FF_FFFF, WHITE)
        } else {
            ink(0x00DC_E5DF, GREY_LIGHT)
        },
        text_dim: ink(0x007A_8B81, GREY_DARK),
        text_faint: ink(0x0049_564E, GREY_DARK),

        accent: ink(0x0034_D399, GREEN_BRIGHT),
        accent_text: ink(0x0005_100B, BLACK),
        header_fg: ink(0x00A7_F3D0, GREEN),
        gutter_fg: ink(0x0049_564E, GREY_DARK),
        gutter_active_fg: ink(0x0005_100B, BLACK),
        gutter_active_bg: ink(0x0034_D399, GREEN_BRIGHT),

        // Emerald belongs to the chrome, so the data keeps hue as its type
        // signal: gold for numbers, teal for paths, sage for the metadata keys.
        number: ink(0x00F2_C46B, YELLOW),
        path: ink(0x002D_D4BF, CYAN),
        key: ink(0x008F_A89B, GREY_LIGHT),
        // A search hit is a temporary overlay rather than part of that
        // language, so it is deliberately foreign to the palette and cannot be
        // mistaken for a value.
        match_bg: ink(0x00E8_79F9, MAGENTA),
        match_fg: ink(0x001A_0A18, BLACK),
        warn: ink(0x00FB_7185, RED),

        // A single-hue density ramp: brighter green means a larger value. It
        // stays dark the whole way up because gold number text is drawn on top.
        heat_cold: ink(0x0008_120E, GREEN),
        heat_mid: ink(0x000F_3A2A, GREEN),
        heat_hot: ink(0x0016_5A3E, GREEN_BRIGHT),
    }
}

fn lerp(from: u8, to: u8, t: f64) -> u8 {
    let value = (f64::from(to) - f64::from(from)).mul_add(t, f64::from(from));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to the u8 range first")]
    let narrowed = value.clamp(0.0, 255.0) as u8;
    narrowed
}

fn blend(from: Ink, to: Ink, t: f64) -> Ink {
    Ink {
        r: lerp(from.r, to.r, t),
        g: lerp(from.g, to.g, t),
        b: lerp(from.b, to.b, t),
        ansi: if t < 0.5 { from.ansi } else { to.ansi },
    }
}

/// Samples the cold to mid to hot ramp at `t` in `0..=1`.
pub fn heat_color(theme: &Theme, t: f64) -> Ink {
    let clamped = t.clamp(0.0, 1.0);
    if clamped < 0.5 {
        blend(theme.heat_cold, theme.heat_mid, clamped * 2.0)
    } else {
        blend(theme.heat_mid, theme.heat_hot, (clamped - 0.5) * 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_theme_respects_color_support_and_text_fallback() {
        let truecolor = default_theme(ColorSupport::TrueColor);
        assert_eq!(truecolor.support, ColorSupport::TrueColor);
        assert_eq!(truecolor.text.ansi, GREY_LIGHT);

        let ansi = default_theme(ColorSupport::Ansi16);
        assert_eq!(ansi.support, ColorSupport::Ansi16);
        assert_eq!(ansi.text, truecolor.text);

        let mono = default_theme(ColorSupport::None);
        assert_eq!(mono.support, ColorSupport::None);
        assert_eq!(mono.text, Ink { r: 0xFF, g: 0xFF, b: 0xFF, ansi: WHITE });
    }

    #[test]
    fn heat_color_clamps_endpoints_and_interpolates_midpoints() {
        let theme = default_theme(ColorSupport::TrueColor);

        assert_eq!(heat_color(&theme, -1.0), theme.heat_cold);
        assert_eq!(heat_color(&theme, 0.0), theme.heat_cold);
        assert_eq!(heat_color(&theme, 0.5), theme.heat_mid);
        assert_eq!(heat_color(&theme, 1.0), theme.heat_hot);
        assert_eq!(heat_color(&theme, 2.5), theme.heat_hot);

        let low_mid = heat_color(&theme, 0.25);
        assert!(low_mid.g >= theme.heat_cold.g && low_mid.g <= theme.heat_mid.g);
        let high_mid = heat_color(&theme, 0.75);
        assert!(high_mid.g >= theme.heat_mid.g && high_mid.g <= theme.heat_hot.g);
        assert!(high_mid.g > low_mid.g);
    }

    #[test]
    fn blend_switches_ansi_slot_at_halfway() {
        let a = Ink { r: 0, g: 0, b: 0, ansi: 2 };
        let b = Ink { r: 200, g: 100, b: 50, ansi: 10 };

        let lower = blend(a, b, 0.25);
        assert_eq!(lower.ansi, 2);
        assert_eq!(lower.r, 50);
        assert_eq!(lower.g, 25);

        let upper = blend(a, b, 0.75);
        assert_eq!(upper.ansi, 10);
        assert_eq!(upper.r, 150);
        assert_eq!(upper.g, 75);
    }

    #[test]
    fn crosshair_levels_rise_monotonically_above_zebra_and_ansi16_selection_contrasts() {
        let theme = default_theme(ColorSupport::TrueColor);
        let luma = |ink: Ink| u32::from(ink.r) + u32::from(ink.g) + u32::from(ink.b);
        assert!(luma(theme.surface) < luma(theme.background));
        assert!(luma(theme.background) < luma(theme.zebra));
        assert!(luma(theme.zebra) < luma(theme.cursor_col_bg));
        assert!(luma(theme.cursor_col_bg) < luma(theme.cursor_row_bg));

        assert_ne!(theme.selection_bg.ansi, theme.text_dim.ansi);
        assert_ne!(theme.selection_bg.ansi, theme.text_faint.ansi);
    }
}
