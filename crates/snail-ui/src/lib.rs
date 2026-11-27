#![doc = include_str!("../README.md")]

mod appearance;
mod canvas;
mod color;
pub mod demo;
mod fonts;
mod geom;
mod i18n;
mod icons;
mod math;
pub mod motion;
mod paint;
mod ppm;
mod raster;
mod theme;
pub mod ttf;
mod ui;

pub use appearance::Appearance;
pub use canvas::goo::{smooth_min, GooField, GooShape, GooWave, LiquidStyle, MAX_GOO_SHAPES};
pub use canvas::goo_scene::{
    GooScene, GooSprite, GooUniforms, GOO_SHADER_SPV, GOO_UNIFORM_WORDS, GOO_WORKGROUP,
    MAX_GOO_SPRITES,
};
pub use canvas::Canvas;
pub use color::Color;
pub use fonts::{
    Align, Family, FontCategory, FontSet, Fonts, GlyphMask, LineMetrics, TextStyle, Typeface,
    Weight, BOLD_TTF, MEDIUM_TTF,
};
pub use geom::{Point, Rect};
pub use i18n::{Language, TextId};
pub use icons::{battery_color, draw_battery, draw_battery_ring, draw_icon, icon_stroke, Icon};
pub use paint::{lerp_color, Gradient, GradientKind, GradientStop, Paint};
pub use ppm::{canvas_hash, encode_ppm};
pub use theme::{TextRole, Theme};
pub use ttf::FontError;
pub use ui::{
    drop_cluster_figures, fnv1a64, latency_wave_plot, ClusterDrop, FrameOutcome, ListItem, Panel,
    Pill, PointerInput, Response, RulerScale, ToastKind, Ui, UiState, WidgetId, DROP_TOGGLE,
    FIELD_ROW, LATENCY_WINDOW, MODULE_HEAD, RULE, RULER, SLIDER_READOUT, STOP_SCALE,
};
