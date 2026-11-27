//! Colors and metrics of the SnailXR menu.

use crate::color::Color;
use crate::fonts::{TextStyle, Weight};

/// Visual constants. Sizes are panel pixels; the default targets a
/// 1280×800 panel shown about 1.1 m wide at arm's length, where 24 px body
/// text stays readable without hinting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub background: Color,
    pub surface: Color,
    pub surface_hover: Color,
    pub surface_active: Color,
    pub border: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub on_accent: Color,
    /// The accent as text or thin lines on the lens plate: the accent
    /// itself on dark appearances, a darker shade of it on light ones so it
    /// keeps 4.5:1 (live values, «al reabrir», the status dot).
    pub accent_ink: Color,
    /// Liquid of the lens controls (selection, slider fill, level drop),
    /// light to dark along the fall of light. Calmer than the drops outside
    /// the lens so it does not compete with them (plan §3.4).
    pub liquid: [Color; 3],
    /// 2-px rim around lens liquid: it draws the edge (3:1 on the plate),
    /// since the liquid itself is close to the plate.
    pub liquid_rim: Color,
    /// Text on lens liquid, always Bold (4.5:1 on every liquid stop).
    pub liquid_ink: Color,
    pub text: Color,
    pub text_dim: Color,
    pub warning: Color,
    pub danger: Color,
    pub radius: f32,
    pub small_radius: f32,
    pub padding: f32,
    pub gap: f32,
    pub row_height: f32,
    pub title_size: f32,
    pub body_size: f32,
    pub small_size: f32,
    /// The one figure each lens screen is about (latency, Hz, resolution).
    pub hero_size: f32,
    /// A setting's current value next to its control (`65 Mbps`, `3.0 s`).
    pub value_size: f32,
    /// Small capitals above a group (`RED`, `AUTOMÁTICO`).
    pub eyebrow_size: f32,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: Color::hex(0x12151B).with_alpha(242),
            surface: Color::hex(0x1E232C),
            surface_hover: Color::hex(0x293040),
            surface_active: Color::hex(0x34405A),
            border: Color::hex(0x3A4252),
            accent: Color::hex(0x4FC3A1),
            accent_hover: Color::hex(0x6FD8B8),
            on_accent: Color::hex(0x0B1A15),
            accent_ink: Color::hex(0x4FC3A1),
            liquid: [
                Color::hex(0x2E5260),
                Color::hex(0x2A3060),
                Color::hex(0x50304C),
            ],
            liquid_rim: Color::hex(0x7FCFC0),
            liquid_ink: Color::hex(0xEEF1F5),
            text: Color::hex(0xEEF1F5),
            text_dim: Color::hex(0x98A2B3),
            warning: Color::hex(0xF5C04F),
            danger: Color::hex(0xF06A6A),
            radius: 16.0,
            small_radius: 10.0,
            padding: 24.0,
            gap: 12.0,
            row_height: 64.0,
            title_size: 34.0,
            body_size: 24.0,
            small_size: 20.0,
            hero_size: 64.0,
            value_size: 30.0,
            eyebrow_size: 18.0,
        }
    }
}

/// Named text roles, so screens do not hard-code sizes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextRole {
    Title,
    Body,
    BodyStrong,
    Small,
    Dim,
    /// Large display figure. Proportional digits: a narrow `1` leaves a
    /// visible hole at this size, so only figures that change while seen
    /// (Pulso's latency) add [`TextStyle::tabular`].
    Hero,
    /// Bold value with fixed-width digits.
    Value,
    /// Dim tracked capitals.
    Eyebrow,
}

/// Tracking of [`TextRole::Eyebrow`] in em: capitals need air to read at
/// 18 px in the headset.
pub const EYEBROW_TRACKING: f32 = 0.08;

impl Theme {
    pub fn text_style(&self, role: TextRole) -> TextStyle {
        match role {
            TextRole::Title => TextStyle::new(self.title_size, Weight::Bold, self.text).display(),
            TextRole::Body => TextStyle::new(self.body_size, Weight::Medium, self.text),
            TextRole::BodyStrong => TextStyle::new(self.body_size, Weight::Bold, self.text),
            TextRole::Small => TextStyle::new(self.small_size, Weight::Medium, self.text),
            TextRole::Dim => TextStyle::new(self.small_size, Weight::Medium, self.text_dim),
            TextRole::Hero => TextStyle::new(self.hero_size, Weight::Bold, self.text).display(),
            TextRole::Value => TextStyle::new(self.value_size, Weight::Bold, self.text).tabular(),
            TextRole::Eyebrow => TextStyle::new(self.eyebrow_size, Weight::Bold, self.text_dim)
                .caps()
                .tracked(EYEBROW_TRACKING),
        }
    }
}
