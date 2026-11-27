//! Renders the widget gallery and the «Rocío» appearances to PPM files for
//! visual review: `cargo run -p snail-ui --example render_demo -- <output-dir>`.

use std::path::PathBuf;

use snail_ui::demo::{self, DemoState};
use snail_ui::{encode_ppm, Appearance, Color, Language, Panel, PointerInput, Theme};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".to_owned()));
    std::fs::create_dir_all(&output)?;
    for (name, tab, language) in [
        ("connect_en", 0, Language::English),
        ("stream_es", 1, Language::Spanish),
        ("general_en", 6, Language::English),
    ] {
        let mut panel = Panel::new(1280, 800, Theme::default())?;
        panel.set_language(language);
        let mut state = DemoState {
            tab,
            ..DemoState::default()
        };
        let started = std::time::Instant::now();
        panel.frame(PointerInput::default(), |ui| {
            demo::build(ui, &mut state);
        });
        let first = started.elapsed();
        // Hover a tab so the second frame repaints with a warm glyph cache.
        let hover = PointerInput {
            position: Some(snail_ui::Point::new(100.0, 185.0)),
            ..PointerInput::default()
        };
        let started = std::time::Instant::now();
        panel.frame(hover, |ui| {
            demo::build(ui, &mut state);
        });
        let warm = started.elapsed();
        let started = std::time::Instant::now();
        let idle = panel.frame(hover, |ui| {
            demo::build(ui, &mut state);
        });
        let idle_time = started.elapsed();
        eprintln!(
            "{name}: first frame {first:?}, warm repaint {warm:?}, idle frame {idle_time:?} (repainted={})",
            idle.repainted
        );
        let path = output.join(format!("{name}.ppm"));
        std::fs::write(&path, encode_ppm(panel.canvas(), Color::hex(0x404040)))?;
        println!("{}", path.display());
    }
    for appearance in Appearance::ALL {
        let started = std::time::Instant::now();
        let canvas = demo::rocio(appearance);
        eprintln!("rocio_{}: {:?}", appearance.key(), started.elapsed());
        let path = output.join(format!("rocio_{}.ppm", appearance.key()));
        std::fs::write(&path, encode_ppm(&canvas, Color::hex(0x404040)))?;
        println!("{}", path.display());

        let path = output.join(format!("type_{}.ppm", appearance.key()));
        let specimen = demo::type_specimen(appearance);
        std::fs::write(&path, encode_ppm(&specimen, Color::hex(0x404040)))?;
        println!("{}", path.display());

        let path = output.join(format!("icons_{}.ppm", appearance.key()));
        let sheet = demo::icon_sheet(appearance);
        std::fs::write(&path, encode_ppm(&sheet, Color::hex(0x404040)))?;
        println!("{}", path.display());

        let mut panel = Panel::with_appearance(1280, 800, appearance)?;
        let mut state = DemoState {
            tab: 1,
            ..DemoState::default()
        };
        panel.frame(PointerInput::default(), |ui| {
            demo::build(ui, &mut state);
        });
        let path = output.join(format!("stream_{}.ppm", appearance.key()));
        std::fs::write(&path, encode_ppm(panel.canvas(), Color::hex(0x404040)))?;
        println!("{}", path.display());
    }
    Ok(())
}
