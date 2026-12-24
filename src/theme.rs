//! Built-in themes and the palette shared by every screen and overlay.
//!
//! A theme is a complete semantic palette, not just an accent colour. `System` is a choice
//! rather than a palette: it resolves to `Light` or `Dark` using the current OS appearance.

use std::sync::OnceLock;

use rune::{Color, oklch, oklcha};

/// Persisted appearance choice. Concrete variants resolve to a fixed palette; `System`
/// follows the OS and switches between the built-in light and dark palettes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
    Midnight,
    Forest,
    Sepia,
    Nord,
    HighContrast,
}

impl ThemeChoice {
    /// Every choice in picker order.
    pub const ALL: [ThemeChoice; 8] = [
        ThemeChoice::System,
        ThemeChoice::Light,
        ThemeChoice::Dark,
        ThemeChoice::Midnight,
        ThemeChoice::Forest,
        ThemeChoice::Sepia,
        ThemeChoice::Nord,
        ThemeChoice::HighContrast,
    ];

    /// Stable key stored in `prefs.json` and accepted by `RUSTONOS_THEME`.
    pub const fn key(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Light => "light",
            ThemeChoice::Dark => "dark",
            ThemeChoice::Midnight => "midnight",
            ThemeChoice::Forest => "forest",
            ThemeChoice::Sepia => "sepia",
            ThemeChoice::Nord => "nord",
            ThemeChoice::HighContrast => "high-contrast",
        }
    }

    /// Parses a stable key or friendly alias. Unknown values are ignored.
    pub fn from_key(value: &str) -> Option<Self> {
        let key = value
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-");
        match key.as_str() {
            "system" | "auto" => Some(ThemeChoice::System),
            "light" => Some(ThemeChoice::Light),
            "dark" => Some(ThemeChoice::Dark),
            "midnight" => Some(ThemeChoice::Midnight),
            "forest" => Some(ThemeChoice::Forest),
            "sepia" => Some(ThemeChoice::Sepia),
            "nord" => Some(ThemeChoice::Nord),
            "high-contrast" | "highcontrast" => Some(ThemeChoice::HighContrast),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            ThemeChoice::System => "System",
            ThemeChoice::Light => "Light",
            ThemeChoice::Dark => "Dark",
            ThemeChoice::Midnight => "Midnight",
            ThemeChoice::Forest => "Forest",
            ThemeChoice::Sepia => "Sepia",
            ThemeChoice::Nord => "Nord",
            ThemeChoice::HighContrast => "High contrast",
        }
    }

    /// Short one-line description shown under the theme name.
    pub const fn description(self) -> &'static str {
        match self {
            ThemeChoice::System => "Follows Windows",
            ThemeChoice::Light => "Warm paper and amber",
            ThemeChoice::Dark => "Warm charcoal and amber",
            ThemeChoice::Midnight => "Deep navy and ice blue",
            ThemeChoice::Forest => "Pine green and gold",
            ThemeChoice::Sepia => "Cream paper and terracotta",
            ThemeChoice::Nord => "Cool gray and teal",
            ThemeChoice::HighContrast => "Maximum contrast",
        }
    }
}

/// A concrete theme ready to paint a frame.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedTheme {
    /// The concrete palette selected by this frame (never `System`).
    pub choice: ThemeChoice,
    /// Whether surfaces are dark. Drives menu chrome and other polarity-sensitive controls.
    pub dark: bool,
    pub palette: Palette,
}

impl ResolvedTheme {
    /// A short description of the concrete appearance, for the System card.
    pub const fn label(&self) -> &'static str {
        self.choice.label()
    }
}

/// Resolves the saved choice to a concrete theme.
///
/// `forced` is the developer/snapshot override (`RUSTONOS_THEME`); `system_dark` is only
/// consulted when the effective choice is `System`. A fixed theme never depends on the OS.
pub fn resolve(
    choice: ThemeChoice,
    system_dark: bool,
    forced: Option<ThemeChoice>,
) -> ResolvedTheme {
    let effective = forced.unwrap_or(choice);
    let concrete = match effective {
        ThemeChoice::System if system_dark => ThemeChoice::Dark,
        ThemeChoice::System => ThemeChoice::Light,
        other => other,
    };
    ResolvedTheme {
        choice: concrete,
        dark: concrete.is_dark(),
        palette: palette(concrete),
    }
}

/// `RUSTONOS_THEME` forces a theme for development, snapshots and tests. It accepts every
/// stable theme key plus `dark`/`light`; invalid values are ignored.
pub fn env_override() -> Option<ThemeChoice> {
    static OVERRIDE: OnceLock<Option<ThemeChoice>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("RUSTONOS_THEME")
            .ok()
            .and_then(|value| ThemeChoice::from_key(&value))
    })
}

impl ThemeChoice {
    const fn is_dark(self) -> bool {
        matches!(
            self,
            ThemeChoice::Dark
                | ThemeChoice::Midnight
                | ThemeChoice::Forest
                | ThemeChoice::HighContrast
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg: Color,
    pub sidebar: Color,
    pub surface: Color,
    pub surface_2: Color,
    pub border: Color,
    pub hairline: Color,
    pub text: Color,
    pub muted: Color,
    pub faint: Color,
    pub accent: Color,
    pub accent_hover: Color,
    /// Second stop of the accent gradient used by the fallback logo mark.
    pub accent_end: Color,
    pub accent_soft: Color,
    pub on_accent: Color,
    pub hover: Color,
    pub press: Color,
    pub danger: Color,
    pub shadow: Color,
    /// Backdrop tint behind the Settings dialog.
    pub scrim: Color,
}

fn palette(choice: ThemeChoice) -> Palette {
    match choice {
        ThemeChoice::System => unreachable!("System must be resolved to a concrete theme"),
        ThemeChoice::Light => light(),
        ThemeChoice::Dark => dark(),
        ThemeChoice::Midnight => midnight(),
        ThemeChoice::Forest => forest(),
        ThemeChoice::Sepia => sepia(),
        ThemeChoice::Nord => nord(),
        ThemeChoice::HighContrast => high_contrast(),
    }
}

fn light() -> Palette {
    let accent = oklch(0.54, 0.162, 45.0);
    let bg = oklch(0.966, 0.006, 78.0);
    Palette {
        bg,
        sidebar: oklch(0.936, 0.008, 78.0),
        surface: oklch(1.0, 0.0, 0.0),
        surface_2: oklch(0.912, 0.006, 78.0),
        border: oklcha(0.2, 0.012, 65.0, 0.13),
        hairline: oklcha(0.2, 0.012, 65.0, 0.085),
        text: oklch(0.215, 0.009, 60.0),
        muted: oklch(0.49, 0.012, 65.0),
        faint: oklch(0.63, 0.01, 70.0),
        accent,
        accent_hover: oklch(0.50, 0.16, 45.0),
        accent_end: oklch(0.47, 0.15, 34.0),
        accent_soft: accent.alpha(0.10),
        on_accent: oklch(0.99, 0.0, 0.0),
        hover: oklcha(0.2, 0.012, 65.0, 0.055),
        press: oklcha(0.2, 0.012, 65.0, 0.095),
        danger: oklch(0.54, 0.185, 26.0),
        shadow: oklcha(0.2, 0.02, 60.0, 0.16),
        scrim: bg.alpha(0.42),
    }
}

fn dark() -> Palette {
    let accent = oklch(0.755, 0.155, 62.0);
    let bg = oklch(0.158, 0.006, 65.0);
    Palette {
        bg,
        sidebar: oklch(0.136, 0.006, 65.0),
        surface: oklch(0.205, 0.007, 65.0),
        surface_2: oklch(0.25, 0.008, 65.0),
        border: oklcha(1.0, 0.0, 0.0, 0.075),
        hairline: oklcha(1.0, 0.0, 0.0, 0.055),
        text: oklch(0.962, 0.004, 80.0),
        muted: oklch(0.705, 0.009, 72.0),
        faint: oklch(0.52, 0.008, 72.0),
        accent,
        accent_hover: oklch(0.80, 0.155, 66.0),
        accent_end: oklch(0.66, 0.16, 42.0),
        accent_soft: accent.alpha(0.13),
        on_accent: oklch(0.17, 0.02, 60.0),
        hover: oklcha(1.0, 0.0, 0.0, 0.045),
        press: oklcha(1.0, 0.0, 0.0, 0.085),
        danger: oklch(0.68, 0.185, 26.0),
        shadow: oklcha(0.0, 0.0, 0.0, 0.46),
        scrim: bg.alpha(0.58),
    }
}

fn midnight() -> Palette {
    let accent = oklch(0.78, 0.12, 220.0);
    let bg = oklch(0.17, 0.022, 258.0);
    Palette {
        bg,
        sidebar: oklch(0.145, 0.02, 258.0),
        surface: oklch(0.215, 0.024, 258.0),
        surface_2: oklch(0.265, 0.028, 258.0),
        border: oklcha(1.0, 0.0, 0.0, 0.085),
        hairline: oklcha(1.0, 0.0, 0.0, 0.06),
        text: oklch(0.965, 0.006, 245.0),
        muted: oklch(0.74, 0.018, 250.0),
        faint: oklch(0.56, 0.02, 252.0),
        accent,
        accent_hover: oklch(0.84, 0.115, 222.0),
        accent_end: oklch(0.64, 0.15, 250.0),
        accent_soft: accent.alpha(0.14),
        on_accent: oklch(0.17, 0.025, 245.0),
        hover: oklcha(1.0, 0.0, 0.0, 0.05),
        press: oklcha(1.0, 0.0, 0.0, 0.095),
        danger: oklch(0.70, 0.17, 25.0),
        shadow: oklcha(0.0, 0.0, 0.0, 0.5),
        scrim: bg.alpha(0.62),
    }
}

fn forest() -> Palette {
    let accent = oklch(0.80, 0.135, 92.0);
    let bg = oklch(0.165, 0.022, 152.0);
    Palette {
        bg,
        sidebar: oklch(0.14, 0.02, 152.0),
        surface: oklch(0.21, 0.025, 152.0),
        surface_2: oklch(0.26, 0.028, 152.0),
        border: oklcha(0.95, 0.02, 140.0, 0.085),
        hairline: oklcha(0.95, 0.02, 140.0, 0.06),
        text: oklch(0.96, 0.008, 120.0),
        muted: oklch(0.73, 0.02, 135.0),
        faint: oklch(0.54, 0.022, 140.0),
        accent,
        accent_hover: oklch(0.86, 0.13, 95.0),
        accent_end: oklch(0.66, 0.14, 158.0),
        accent_soft: accent.alpha(0.14),
        on_accent: oklch(0.19, 0.03, 130.0),
        hover: oklcha(0.95, 0.02, 140.0, 0.055),
        press: oklcha(0.95, 0.02, 140.0, 0.10),
        danger: oklch(0.69, 0.17, 27.0),
        shadow: oklcha(0.0, 0.0, 0.0, 0.48),
        scrim: bg.alpha(0.62),
    }
}

fn sepia() -> Palette {
    let accent = oklch(0.525, 0.145, 40.0);
    let bg = oklch(0.955, 0.018, 86.0);
    Palette {
        bg,
        sidebar: oklch(0.925, 0.022, 84.0),
        surface: oklch(0.985, 0.012, 86.0),
        surface_2: oklch(0.905, 0.024, 82.0),
        border: oklcha(0.3, 0.025, 70.0, 0.16),
        hairline: oklcha(0.3, 0.025, 70.0, 0.10),
        text: oklch(0.235, 0.025, 55.0),
        muted: oklch(0.43, 0.03, 60.0),
        faint: oklch(0.58, 0.03, 65.0),
        accent,
        accent_hover: oklch(0.48, 0.15, 40.0),
        accent_end: oklch(0.47, 0.13, 28.0),
        accent_soft: accent.alpha(0.12),
        on_accent: oklch(0.985, 0.015, 85.0),
        hover: oklcha(0.25, 0.03, 65.0, 0.055),
        press: oklcha(0.25, 0.03, 65.0, 0.095),
        danger: oklch(0.50, 0.18, 27.0),
        shadow: oklcha(0.25, 0.04, 60.0, 0.15),
        scrim: bg.alpha(0.45),
    }
}

fn nord() -> Palette {
    let accent = oklch(0.50, 0.10, 220.0);
    let bg = oklch(0.955, 0.010, 235.0);
    Palette {
        bg,
        sidebar: oklch(0.92, 0.015, 235.0),
        surface: oklch(0.985, 0.008, 235.0),
        surface_2: oklch(0.90, 0.018, 235.0),
        border: oklcha(0.3, 0.03, 245.0, 0.16),
        hairline: oklcha(0.3, 0.03, 245.0, 0.10),
        text: oklch(0.24, 0.025, 250.0),
        muted: oklch(0.45, 0.03, 248.0),
        faint: oklch(0.60, 0.028, 245.0),
        accent,
        accent_hover: oklch(0.45, 0.105, 220.0),
        accent_end: oklch(0.46, 0.11, 248.0),
        accent_soft: accent.alpha(0.12),
        on_accent: oklch(0.985, 0.006, 230.0),
        hover: oklcha(0.25, 0.03, 245.0, 0.055),
        press: oklcha(0.25, 0.03, 245.0, 0.10),
        danger: oklch(0.51, 0.175, 27.0),
        shadow: oklcha(0.22, 0.04, 250.0, 0.16),
        scrim: bg.alpha(0.45),
    }
}

fn high_contrast() -> Palette {
    let accent = oklch(0.90, 0.19, 102.0);
    let bg = oklch(0.075, 0.0, 0.0);
    Palette {
        bg,
        sidebar: oklch(0.055, 0.0, 0.0),
        surface: oklch(0.12, 0.0, 0.0),
        surface_2: oklch(0.19, 0.0, 0.0),
        border: oklcha(1.0, 0.0, 0.0, 0.32),
        hairline: oklcha(1.0, 0.0, 0.0, 0.24),
        text: oklch(0.995, 0.0, 0.0),
        muted: oklch(0.84, 0.0, 0.0),
        faint: oklch(0.70, 0.0, 0.0),
        accent,
        accent_hover: oklch(0.95, 0.17, 105.0),
        accent_end: oklch(0.78, 0.17, 95.0),
        accent_soft: accent.alpha(0.18),
        on_accent: oklch(0.11, 0.01, 100.0),
        hover: oklcha(1.0, 0.0, 0.0, 0.09),
        press: oklcha(1.0, 0.0, 0.0, 0.16),
        danger: oklch(0.72, 0.19, 25.0),
        shadow: oklcha(0.0, 0.0, 0.0, 0.65),
        scrim: bg.alpha(0.72),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `rune::Color` channels are already linear sRGB.
    fn luminance(color: Color) -> f32 {
        0.2126 * color.r.max(0.0) + 0.7152 * color.g.max(0.0) + 0.0722 * color.b.max(0.0)
    }

    fn contrast(a: Color, b: Color) -> f32 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    fn concrete_themes() -> impl Iterator<Item = ThemeChoice> {
        ThemeChoice::ALL
            .into_iter()
            .filter(|choice| *choice != ThemeChoice::System)
    }

    #[test]
    fn keys_round_trip_and_unknown_values_are_rejected() {
        for choice in ThemeChoice::ALL {
            assert_eq!(ThemeChoice::from_key(choice.key()), Some(choice));
        }
        assert_eq!(
            ThemeChoice::from_key("  HIGH_CONTRAST "),
            Some(ThemeChoice::HighContrast)
        );
        assert_eq!(ThemeChoice::from_key("not-a-theme"), None);
        assert_eq!(ThemeChoice::from_key(""), None);
    }

    #[test]
    fn system_follows_the_os_while_fixed_themes_ignore_it() {
        let light = resolve(ThemeChoice::System, false, None);
        let dark = resolve(ThemeChoice::System, true, None);
        assert_eq!(light.choice, ThemeChoice::Light);
        assert_eq!(dark.choice, ThemeChoice::Dark);
        assert!(!light.dark);
        assert!(dark.dark);

        for choice in concrete_themes() {
            let on_light = resolve(choice, false, None);
            let on_dark = resolve(choice, true, None);
            assert_eq!(on_light.choice, choice);
            assert_eq!(on_dark.choice, choice);
            assert_eq!(on_light.dark, on_dark.dark);
        }
    }

    #[test]
    fn forced_theme_overrides_the_saved_choice() {
        let resolved = resolve(ThemeChoice::Light, true, Some(ThemeChoice::Midnight));
        assert_eq!(resolved.choice, ThemeChoice::Midnight);
        assert!(resolved.dark);
    }

    #[test]
    fn every_theme_meets_text_contrast_targets() {
        for choice in concrete_themes() {
            let p = resolve(choice, false, None).palette;
            let pairs = [
                ("text/bg", p.text, p.bg),
                ("text/surface", p.text, p.surface),
                ("text/surface_2", p.text, p.surface_2),
                ("muted/bg", p.muted, p.bg),
                ("muted/surface", p.muted, p.surface),
                ("muted/surface_2", p.muted, p.surface_2),
                ("accent/bg", p.accent, p.bg),
                ("accent/surface", p.accent, p.surface),
                ("on_accent/accent", p.on_accent, p.accent),
                ("on_accent/accent_hover", p.on_accent, p.accent_hover),
                ("danger/bg", p.danger, p.bg),
            ];
            for (name, fg, bg) in pairs {
                let ratio = contrast(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{} {} contrast {:.2} is below 4.5",
                    choice.key(),
                    name,
                    ratio
                );
            }
        }
    }
}
