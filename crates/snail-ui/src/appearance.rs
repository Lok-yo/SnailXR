//! Appearances of the «Rocío» menu (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §4):
//! widget colors ([`Theme`]), liquid shading ([`LiquidStyle`]) and the
//! colors drawn on top of the liquid, and the font category.

use crate::canvas::goo::LiquidStyle;
use crate::color::Color;
use crate::fonts::FontCategory;
use crate::geom::Point;
use crate::theme::Theme;

/// A user-selectable look. A local Quest setting (`appearance=<key>`); it
/// never travels to the PC.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Appearance {
    /// Iridescent night nacre with a mint accent. The default; its widget
    /// theme is exactly [`Theme::default`].
    #[default]
    Nacar,
    /// Glossy aqua glass, sky and grass.
    FrutigerAereo,
    /// Milk cream with soap-bubble rims.
    CreamBubbles,
    /// Candy pink with a mint accent.
    PinkBubblegum,
}

impl Appearance {
    pub const ALL: [Self; 4] = [
        Self::Nacar,
        Self::FrutigerAereo,
        Self::CreamBubbles,
        Self::PinkBubblegum,
    ];

    /// Stable key for the settings file.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Nacar => "nacar",
            Self::FrutigerAereo => "frutiger_aereo",
            Self::CreamBubbles => "cream_bubbles",
            Self::PinkBubblegum => "pink_bubblegum",
        }
    }

    /// Parses [`Self::key`]; unknown values give `None` so the caller can
    /// keep the default.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.key() == key.trim())
    }

    /// Display name. These are proper names, the same in every language.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nacar => "Nácar",
            Self::FrutigerAereo => "Frutiger aéreo",
            Self::CreamBubbles => "Cream & bubbles",
            Self::PinkBubblegum => "Pink bubblegum",
        }
    }

    /// Fonts: display family for titles, text family for the rest.
    pub const fn font_category(self) -> FontCategory {
        match self {
            Self::Nacar => FontCategory::GeometricTech,
            Self::FrutigerAereo => FontCategory::BrightHumanist,
            Self::CreamBubbles => FontCategory::SoftRounded,
            Self::PinkBubblegum => FontCategory::Bubblegum,
        }
    }

    /// Light appearances put dark text on light surfaces.
    pub const fn is_light(self) -> bool {
        !matches!(self, Self::Nacar)
    }

    /// Widget colors for the lens screens.
    pub fn theme(self) -> Theme {
        let base = Theme::default();
        match self {
            Self::Nacar => base,
            Self::FrutigerAereo => Theme {
                background: Color::hex(0xEAF8FF).with_alpha(235),
                surface: Color::hex(0xFFFFFF),
                surface_hover: Color::hex(0xDDF3FD),
                surface_active: Color::hex(0xBCE6F8),
                border: Color::hex(0x8FC7E2),
                accent: Color::hex(0x4CBF3A),
                accent_hover: Color::hex(0x62D24F),
                on_accent: Color::hex(0x0E3550),
                accent_ink: Color::hex(0x317B25),
                liquid: [
                    Color::hex(0xD4F3FF),
                    Color::hex(0xA6DEF7),
                    Color::hex(0x78C6EC),
                ],
                liquid_rim: Color::hex(0x2F8FC8),
                liquid_ink: Color::hex(0x0E3550),
                text: Color::hex(0x0E3550),
                text_dim: Color::hex(0x4A6F88),
                warning: Color::hex(0xB97F00),
                danger: Color::hex(0xD03E3E),
                ..base
            },
            Self::CreamBubbles => Theme {
                background: Color::hex(0xFFF9F1).with_alpha(235),
                surface: Color::hex(0xF7EBDA),
                surface_hover: Color::hex(0xF0DDC5),
                surface_active: Color::hex(0xE6CBAD),
                border: Color::hex(0xD4B693),
                accent: Color::hex(0xCF8F4E),
                accent_hover: Color::hex(0xDDA266),
                on_accent: Color::hex(0x2E1F15),
                accent_ink: Color::hex(0x8E5B26),
                liquid: [
                    Color::hex(0xFFF4E6),
                    Color::hex(0xF2DEC4),
                    Color::hex(0xE3C29E),
                ],
                liquid_rim: Color::hex(0xA87A4E),
                liquid_ink: Color::hex(0x4A3426),
                text: Color::hex(0x4A3426),
                text_dim: Color::hex(0x86695A),
                warning: Color::hex(0xB97F00),
                danger: Color::hex(0xC24A3A),
                ..base
            },
            Self::PinkBubblegum => Theme {
                background: Color::hex(0xFFF0F7).with_alpha(235),
                surface: Color::hex(0xFFE1EF),
                surface_hover: Color::hex(0xFFCFE4),
                surface_active: Color::hex(0xFFB6D7),
                border: Color::hex(0xF39BC3),
                accent: Color::hex(0x2FD4AE),
                accent_hover: Color::hex(0x4FE2C0),
                on_accent: Color::hex(0x0B3A30),
                accent_ink: Color::hex(0x17715D),
                liquid: [
                    Color::hex(0xFFDDEC),
                    Color::hex(0xFFBCDA),
                    Color::hex(0xFF97C5),
                ],
                liquid_rim: Color::hex(0xD8488C),
                liquid_ink: Color::hex(0x4A1036),
                text: Color::hex(0x4A1036),
                text_dim: Color::hex(0x8C4E73),
                warning: Color::hex(0xB97F00),
                danger: Color::hex(0xD0304A),
                ..base
            },
        }
    }

    /// Liquid shading of drops, neck and lens.
    pub fn liquid(self) -> LiquidStyle {
        let light = Point::new(-0.55, -0.85);
        match self {
            Self::Nacar => LiquidStyle {
                body: [
                    Color::hex(0x2A4A57).with_alpha(235),
                    Color::hex(0x252A52).with_alpha(235),
                    Color::hex(0x4A2A44).with_alpha(235),
                ],
                core_opacity: 0.82,
                rim: [
                    Color::hex(0x9EE7D8),
                    Color::hex(0xB9B4FF),
                    Color::hex(0xFFC9E3),
                ],
                rim_width: 7.0,
                rim_strength: 0.78,
                glare: Color::WHITE,
                glare_strength: 0.55,
                light,
            },
            Self::FrutigerAereo => LiquidStyle {
                body: [
                    Color::hex(0xB8ECFF).with_alpha(235),
                    Color::hex(0x4CC0F0).with_alpha(235),
                    Color::hex(0x1C86C8).with_alpha(240),
                ],
                core_opacity: 0.86,
                rim: [
                    Color::hex(0xFFFFFF),
                    Color::hex(0xCFF6FF),
                    Color::hex(0xA6EC8E),
                ],
                rim_width: 6.0,
                rim_strength: 0.7,
                glare: Color::WHITE,
                glare_strength: 0.9,
                light,
            },
            Self::CreamBubbles => LiquidStyle {
                body: [
                    Color::hex(0xFFFFFF).with_alpha(240),
                    Color::hex(0xF7EBDA).with_alpha(240),
                    Color::hex(0xEBD3B8).with_alpha(245),
                ],
                core_opacity: 0.94,
                rim: [
                    Color::hex(0xC9B6FF),
                    Color::hex(0xA8E6E0),
                    Color::hex(0xFFC8A8),
                ],
                rim_width: 8.0,
                rim_strength: 0.85,
                glare: Color::WHITE,
                glare_strength: 0.7,
                light,
            },
            Self::PinkBubblegum => LiquidStyle {
                body: [
                    Color::hex(0xFFC1DE).with_alpha(240),
                    Color::hex(0xFF6FAE).with_alpha(240),
                    Color::hex(0xE0307F).with_alpha(245),
                ],
                core_opacity: 0.9,
                rim: [
                    Color::hex(0xFFFFFF),
                    Color::hex(0xB98CFF),
                    Color::hex(0xFFE3F1),
                ],
                rim_width: 7.0,
                rim_strength: 0.75,
                glare: Color::WHITE,
                glare_strength: 0.85,
                light,
            },
        }
    }

    /// Icons and labels drawn on top of the drops.
    pub fn on_liquid(self) -> Color {
        match self {
            Self::Nacar => Color::hex(0xE8EDF5),
            Self::FrutigerAereo | Self::PinkBubblegum => Color::WHITE,
            Self::CreamBubbles => Color::hex(0x4A3426),
        }
    }

    /// Plate under the lens screen, so its text reads over any game. Light
    /// appearances use a light plate at 92 % opacity (§4 of the plan).
    pub fn lens_plate(self) -> Color {
        match self {
            Self::Nacar => Color::hex(0x12151B).with_alpha(225),
            Self::FrutigerAereo => Color::hex(0xF3FBFF).with_alpha(235),
            Self::CreamBubbles => Color::hex(0xFFFAF3).with_alpha(235),
            Self::PinkBubblegum => Color::hex(0xFFF3F8).with_alpha(235),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance contrast of two opaque colors.
    fn contrast(a: Color, b: Color) -> f32 {
        fn channel(value: u8) -> f32 {
            let c = f32::from(value) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        let luminance =
            |c: Color| 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn keys_round_trip_and_default_is_nacar() {
        for appearance in Appearance::ALL {
            assert_eq!(Appearance::from_key(appearance.key()), Some(appearance));
        }
        assert_eq!(
            Appearance::from_key(" cream_bubbles\n"),
            Some(Appearance::CreamBubbles)
        );
        assert_eq!(Appearance::from_key("neon"), None);
        assert_eq!(Appearance::default(), Appearance::Nacar);
        assert_eq!(Appearance::Nacar.theme(), Theme::default());
    }

    #[test]
    fn text_is_readable_on_every_surface() {
        for appearance in Appearance::ALL {
            let theme = appearance.theme();
            let plate = appearance.lens_plate().with_alpha(255);
            for (name, fg, bg, minimum) in [
                ("text/plate", theme.text, plate, 7.0),
                ("text/surface", theme.text, theme.surface, 4.5),
                ("text/active", theme.text, theme.surface_active, 4.5),
                ("dim/plate", theme.text_dim, plate, 4.5),
                ("on_accent/accent", theme.on_accent, theme.accent, 4.5),
                // The lens screen paints `background` as its plate (HUD-2).
                (
                    "dim/background",
                    theme.text_dim,
                    theme.background.with_alpha(255),
                    4.5,
                ),
                ("accent_ink/plate", theme.accent_ink, plate, 4.5),
                (
                    "accent_ink/background",
                    theme.accent_ink,
                    theme.background.with_alpha(255),
                    4.5,
                ),
                ("accent_ink/surface", theme.accent_ink, theme.surface, 4.5),
                ("liquid_ink/liquid0", theme.liquid_ink, theme.liquid[0], 4.5),
                ("liquid_ink/liquid1", theme.liquid_ink, theme.liquid[1], 4.5),
                ("liquid_ink/liquid2", theme.liquid_ink, theme.liquid[2], 4.5),
                (
                    "rim/background",
                    theme.liquid_rim,
                    theme.background.with_alpha(255),
                    3.0,
                ),
                ("rim/plate", theme.liquid_rim, plate, 3.0),
            ] {
                let ratio = contrast(fg, bg);
                assert!(
                    ratio >= minimum,
                    "{} {name}: contrast {ratio:.2} < {minimum}",
                    appearance.key()
                );
            }
        }
    }
}
