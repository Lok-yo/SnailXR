//! Golden images of the widget gallery and of the «Rocío» appearances.
//! Hashes cover the raw premultiplied
//! pixels; the renderer is bit-identical across hosts (see README).
//!
//! On mismatch, set `SNAIL_UI_GOLDEN_DIR=<dir>` to write the `.ppm` files,
//! review them, and update the hash below if the change is intended.

use snail_ui::demo::{self, DemoState};
use snail_ui::{
    canvas_hash, encode_ppm, Appearance, Canvas, Color, Language, Panel, Point, PointerInput, Theme,
};

fn render(name: &str, tab: usize, language: Language, pointer: Option<Point>) -> u64 {
    render_themed(name, tab, language, pointer, Theme::default())
}

fn render_themed(
    name: &str,
    tab: usize,
    language: Language,
    pointer: Option<Point>,
    theme: Theme,
) -> u64 {
    let mut panel = Panel::new(1280, 800, theme).unwrap();
    panel.set_language(language);
    let mut state = DemoState {
        tab,
        ..DemoState::default()
    };
    let input = PointerInput {
        position: pointer,
        ..PointerInput::default()
    };
    let outcome = panel.frame(input, |ui| {
        demo::build(ui, &mut state);
    });
    assert!(outcome.repainted);
    save(name, panel.canvas());
    canvas_hash(panel.canvas())
}

fn save(name: &str, canvas: &Canvas) {
    if let Some(directory) = std::env::var_os("SNAIL_UI_GOLDEN_DIR") {
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join(format!("{name}.ppm")),
            encode_ppm(canvas, Color::hex(0x404040)),
        )
        .unwrap();
    }
}

fn rocio(appearance: Appearance) -> u64 {
    let canvas = snail_ui::demo::rocio(appearance);
    let name = format!("rocio_{}", appearance.key());
    save(&name, &canvas);
    canvas_hash(&canvas)
}

fn check(name: &str, actual: u64, expected: u64) {
    assert_eq!(
        actual, expected,
        "{name}: golden hash changed to {actual:#018x}; render with SNAIL_UI_GOLDEN_DIR, review, update"
    );
}

#[test]
fn connect_screen_english() {
    check(
        "connect_en",
        render("connect_en", 0, Language::English, None),
        CONNECT_EN,
    );
}

#[test]
fn stream_screen_spanish() {
    check(
        "stream_es",
        render("stream_es", 1, Language::Spanish, None),
        STREAM_ES,
    );
}

#[test]
fn general_screen_with_progress_ring() {
    check(
        "general_en",
        render("general_en", 6, Language::English, None),
        GENERAL_EN,
    );
}

#[test]
fn hover_changes_pixels() {
    // Pointer over the "Stream" tab of the Connect screen.
    let hovered = render(
        "connect_en_hover",
        0,
        Language::English,
        Some(Point::new(100.0, 185.0)),
    );
    check("connect_en_hover", hovered, CONNECT_EN_HOVER);
    assert_ne!(hovered, CONNECT_EN);
}

#[test]
fn rocio_liquid_in_every_appearance() {
    for (appearance, expected) in [
        (Appearance::Nacar, ROCIO_NACAR),
        (Appearance::FrutigerAereo, ROCIO_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, ROCIO_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, ROCIO_PINK_BUBBLEGUM),
    ] {
        check(
            &format!("rocio_{}", appearance.key()),
            rocio(appearance),
            expected,
        );
    }
}

/// The «Gota» layer scene: CPU reference of the shader (BUB-5). The GPU test
/// in snail-openxr-client compares the shader against this same scene.
#[test]
fn rocio_scene_in_every_appearance() {
    for (appearance, expected) in [
        (Appearance::Nacar, SCENE_NACAR),
        (Appearance::FrutigerAereo, SCENE_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, SCENE_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, SCENE_PINK_BUBBLEGUM),
    ] {
        let (scene, atlas) = demo::rocio_scene(appearance, 0.0);
        let (width, height) = demo::ROCIO_SIZE;
        let mut canvas = Canvas::new(width, height);
        canvas.goo_scene(&scene, &atlas);
        let name = format!("scene_{}", appearance.key());
        save(&name, &canvas);
        check(&name, canvas_hash(&canvas), expected);
    }
}

#[test]
fn light_appearances_theme_the_widgets() {
    let nacar = render_themed(
        "stream_nacar",
        1,
        Language::English,
        None,
        Appearance::Nacar.theme(),
    );
    assert_eq!(
        nacar,
        render("stream_en", 1, Language::English, None),
        "Nácar is the current theme"
    );
    for (appearance, expected) in [
        (Appearance::FrutigerAereo, STREAM_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, STREAM_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, STREAM_PINK_BUBBLEGUM),
    ] {
        let name = format!("stream_{}", appearance.key());
        check(
            &name,
            render_themed(&name, 1, Language::English, None, appearance.theme()),
            expected,
        );
    }
}

#[test]
fn appearances_with_their_fonts() {
    for (appearance, expected) in [
        (Appearance::Nacar, FONTS_NACAR),
        (Appearance::FrutigerAereo, FONTS_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, FONTS_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, FONTS_PINK_BUBBLEGUM),
    ] {
        let name = format!("fonts_{}", appearance.key());
        let mut panel = Panel::with_appearance(1280, 800, appearance).unwrap();
        let mut state = DemoState {
            tab: 1,
            ..DemoState::default()
        };
        panel.frame(PointerInput::default(), |ui| {
            demo::build(ui, &mut state);
        });
        save(&name, panel.canvas());
        check(&name, canvas_hash(panel.canvas()), expected);
    }
}

#[test]
fn icons_in_every_appearance() {
    for (appearance, expected) in [
        (Appearance::Nacar, ICONS_NACAR),
        (Appearance::FrutigerAereo, ICONS_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, ICONS_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, ICONS_PINK_BUBBLEGUM),
    ] {
        let name = format!("icons_{}", appearance.key());
        let canvas = snail_ui::demo::icon_sheet(appearance);
        save(&name, &canvas);
        check(&name, canvas_hash(&canvas), expected);
    }
}

#[test]
fn text_roles_in_every_appearance() {
    for (appearance, expected) in [
        (Appearance::Nacar, TYPE_NACAR),
        (Appearance::FrutigerAereo, TYPE_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, TYPE_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, TYPE_PINK_BUBBLEGUM),
    ] {
        let name = format!("type_{}", appearance.key());
        let canvas = snail_ui::demo::type_specimen(appearance);
        save(&name, &canvas);
        check(&name, canvas_hash(&canvas), expected);
    }
}

#[test]
fn lens_skeleton_in_every_appearance_and_language() {
    let (width, height) = demo::LENS_SKELETON_SIZE;
    for (appearance, expected) in [
        (Appearance::Nacar, SKELETON_NACAR),
        (Appearance::FrutigerAereo, SKELETON_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, SKELETON_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, SKELETON_PINK_BUBBLEGUM),
    ] {
        for (language, expected) in Language::ALL.into_iter().zip(expected) {
            let name = format!("skeleton_{}_{}", appearance.key(), language.code());
            let mut panel = Panel::with_appearance(width, height, appearance).unwrap();
            panel.set_language(language);
            panel.frame(PointerInput::default(), demo::lens_skeleton);
            save(&name, panel.canvas());
            check(&name, canvas_hash(panel.canvas()), expected);
        }
    }
}

#[test]
fn gota_controls_in_every_appearance_and_language() {
    let (width, height) = demo::LENS_SKELETON_SIZE;
    for (appearance, expected) in [
        (Appearance::Nacar, GOTA_NACAR),
        (Appearance::FrutigerAereo, GOTA_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, GOTA_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, GOTA_PINK_BUBBLEGUM),
    ] {
        for (language, expected) in Language::ALL.into_iter().zip(expected) {
            let name = format!("gota_{}_{}", appearance.key(), language.code());
            let mut panel = Panel::with_appearance(width, height, appearance).unwrap();
            panel.set_language(language);
            let mut state = demo::GotaState::default();
            panel.frame(PointerInput::default(), |ui| {
                demo::gota_controls(ui, &mut state)
            });
            save(&name, panel.canvas());
            check(&name, canvas_hash(panel.canvas()), expected);
        }
    }
}

#[test]
fn instrumento_controls_in_every_appearance_and_language() {
    let (width, height) = demo::LENS_SKELETON_SIZE;
    for (appearance, expected) in [
        (Appearance::Nacar, INSTRUMENTO_NACAR),
        (Appearance::FrutigerAereo, INSTRUMENTO_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, INSTRUMENTO_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, INSTRUMENTO_PINK_BUBBLEGUM),
    ] {
        for (language, expected) in Language::ALL.into_iter().zip(expected) {
            let name = format!("instrumento_{}_{}", appearance.key(), language.code());
            let mut panel = Panel::with_appearance(width, height, appearance).unwrap();
            panel.set_language(language);
            let mut state = demo::InstrumentoState::default();
            panel.frame(PointerInput::default(), |ui| {
                demo::instrumento_controls(ui, &mut state)
            });
            save(&name, panel.canvas());
            check(&name, canvas_hash(panel.canvas()), expected);
        }
    }
}

#[test]
fn pulso_live_in_every_appearance_and_language() {
    let (width, height) = demo::LENS_SKELETON_SIZE;
    let samples = demo::demo_latency_samples();
    for (appearance, expected) in [
        (Appearance::Nacar, PULSO_NACAR),
        (Appearance::FrutigerAereo, PULSO_FRUTIGER_AEREO),
        (Appearance::CreamBubbles, PULSO_CREAM_BUBBLES),
        (Appearance::PinkBubblegum, PULSO_PINK_BUBBLEGUM),
    ] {
        for (language, expected) in Language::ALL.into_iter().zip(expected) {
            let name = format!("pulso_{}_{}", appearance.key(), language.code());
            let mut panel = Panel::with_appearance(width, height, appearance).unwrap();
            panel.set_language(language);
            panel.frame(PointerInput::default(), |ui| demo::pulso_live(ui, &samples));
            save(&name, panel.canvas());
            check(&name, canvas_hash(panel.canvas()), expected);
        }
    }
}

const CONNECT_EN: u64 = 0x6d42_a0de_29df_240f;
const STREAM_ES: u64 = 0x3228_c30c_e1bd_dee8;
const GENERAL_EN: u64 = 0x9b37_2d0d_c92a_2948;
const CONNECT_EN_HOVER: u64 = 0xbd0a_4577_0352_a52e;
const SCENE_NACAR: u64 = 0xc871_a482_00fd_a329;
const SCENE_FRUTIGER_AEREO: u64 = 0xbf6f_8a4b_ecbe_6b2b;
const SCENE_CREAM_BUBBLES: u64 = 0xacb5_9215_c407_cbc0;
const SCENE_PINK_BUBBLEGUM: u64 = 0xd6ee_bca6_54cb_ca0a;
const ROCIO_NACAR: u64 = 0xe47d_fb70_a2a2_5d76;
const ROCIO_FRUTIGER_AEREO: u64 = 0x8ca3_a354_9097_4ab6;
const ROCIO_CREAM_BUBBLES: u64 = 0x0757_39bc_2070_0f01;
const ROCIO_PINK_BUBBLEGUM: u64 = 0x3716_df67_bd96_1a81;
const STREAM_FRUTIGER_AEREO: u64 = 0x9803_2b51_db08_82c1;
const STREAM_CREAM_BUBBLES: u64 = 0xcfb1_c049_f2d5_f703;
const STREAM_PINK_BUBBLEGUM: u64 = 0x79ff_ce88_17bd_e874;
const FONTS_NACAR: u64 = 0x058e_62d5_73b5_e137;
const FONTS_FRUTIGER_AEREO: u64 = 0xe3a2_8e69_0048_b304;
const FONTS_CREAM_BUBBLES: u64 = 0xfb44_f4f9_fab4_5d8e;
const FONTS_PINK_BUBBLEGUM: u64 = 0x0f65_42ae_52ec_df85;
const ICONS_NACAR: u64 = 0xb117_778d_1fac_0f4d;
const ICONS_FRUTIGER_AEREO: u64 = 0xc584_aa6f_231b_7a99;
const ICONS_CREAM_BUBBLES: u64 = 0x8b6b_a3fe_ce1f_065a;
const ICONS_PINK_BUBBLEGUM: u64 = 0x41d9_de6f_3a2b_f339;
const TYPE_NACAR: u64 = 0x7df0_1ce8_97a8_f96e;
const TYPE_FRUTIGER_AEREO: u64 = 0xba87_cdba_fe18_2767;
const TYPE_CREAM_BUBBLES: u64 = 0xff3e_bf41_f8e5_f445;
const TYPE_PINK_BUBBLEGUM: u64 = 0x1ff0_2c2c_4a80_3833;
const SKELETON_NACAR: [u64; 2] = [0x727f_c046_1f3a_5429, 0x9a0c_7d34_13cf_d870];
const SKELETON_FRUTIGER_AEREO: [u64; 2] = [0x1d1a_183b_5dd5_fd9b, 0xe36a_7858_d2a7_f327];
const SKELETON_CREAM_BUBBLES: [u64; 2] = [0xfcdc_f852_4ab7_6027, 0x1846_6798_3547_cbd6];
const SKELETON_PINK_BUBBLEGUM: [u64; 2] = [0x46da_509c_12ff_6289, 0xef92_d8e7_169d_5148];
const GOTA_NACAR: [u64; 2] = [0x5361_c9a2_60a4_3092, 0xf52b_ae04_7523_06e5];
const GOTA_FRUTIGER_AEREO: [u64; 2] = [0xf7b6_95e2_b217_77ac, 0x6f38_7ea9_744b_1d1e];
const GOTA_CREAM_BUBBLES: [u64; 2] = [0x1f2d_eb06_b292_8747, 0xf579_1668_ad18_5b66];
const GOTA_PINK_BUBBLEGUM: [u64; 2] = [0xf40d_2d3c_9d5d_44c2, 0xcbea_56e1_ee50_1d52];
const INSTRUMENTO_NACAR: [u64; 2] = [0xcce3_c425_439c_0d47, 0x24c2_b155_46ae_4ea1];
const INSTRUMENTO_FRUTIGER_AEREO: [u64; 2] = [0x1587_91d8_c788_2908, 0x56d1_5653_0017_1366];
const INSTRUMENTO_CREAM_BUBBLES: [u64; 2] = [0x50d8_dc15_7f9b_4f28, 0xd11a_ddcc_9e86_f950];
const INSTRUMENTO_PINK_BUBBLEGUM: [u64; 2] = [0x8213_149c_9186_34d4, 0xf8de_db8e_0166_913b];
const PULSO_NACAR: [u64; 2] = [0xc6e5_7f5a_de8d_49dc, 0xf9f3_c5e3_466d_2b63];
const PULSO_FRUTIGER_AEREO: [u64; 2] = [0x5edb_abf1_2851_3a5c, 0x11d0_c77b_61cc_05b0];
const PULSO_CREAM_BUBBLES: [u64; 2] = [0x3dad_4bc0_4f40_ddd2, 0xb1ab_4190_6ee6_8a51];
const PULSO_PINK_BUBBLEGUM: [u64; 2] = [0xb2c7_24cd_7fcb_bdb0, 0x6c82_382c_8089_3cbf];
