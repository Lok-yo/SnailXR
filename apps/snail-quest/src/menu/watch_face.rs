//! Pictures of the controller watch (plan `BUBBLE_MENU_ROCIO_PLAN.md`, §5,
//! BUB-7) and the thread that paints them.
//!
//! The atlas of the watch's «Gota» layer holds the face (time and date),
//! the battery drop (level ring and percent) and the Monitor icon. A small
//! thread repaints it when the minute or the battery changes and reads the
//! headset battery every 30 s, so the XR thread never paints, never calls
//! into Java and never waits: it takes the newest atlas with `try_lock`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use snail_openxr_client::OverlayImage;
use snail_ui::{
    battery_color, draw_icon, Align, Appearance, Canvas, Fonts, Icon, Point, Rect, TextStyle,
    Weight,
};

use super::battery::{BatteryReader, BatterySource, HeadsetBattery};
use super::clock::LocalTime;
use super::watch::{FACE_SIZE, WATCH_PX_PER_M};
use crate::settings::ClockFormat;

/// Atlas of the watch layer.
pub(crate) const ATLAS_SIZE: (u32, u32) = (304, 224);
/// Round drop cells, and the drop diameter their content is drawn for.
const CELL: f32 = 96.0;
pub(crate) const CONTENT_DIAMETER: f32 = 84.0;
const CELLS_TOP: f32 = 124.0;
/// How often the headset battery is read (plan §5.3).
const BATTERY_POLL: Duration = Duration::from_secs(30);

/// The «Clip» drop of the watch (RFC-0010 R8), shown while clips are on.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ClipBadge {
    /// The PC's replay buffer is recording.
    pub recording: bool,
    /// A clip is being written.
    pub saving: bool,
}

/// What the face shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FaceContent {
    pub time: LocalTime,
    pub clock: ClockFormat,
    pub battery: Option<HeadsetBattery>,
    pub clip: Option<ClipBadge>,
}

impl FaceContent {
    /// The same picture (minute, hour format, battery percent and charging).
    fn looks_like(&self, other: &Self) -> bool {
        let battery = |content: &Self| {
            content
                .battery
                .map(|battery| (battery.percent(), battery.charging))
        };
        self.time.same_minute(other.time)
            && self.clock == other.clock
            && battery(self) == battery(other)
            && self.clip == other.clip
    }

    #[cfg(test)]
    pub(crate) fn sample() -> Self {
        Self {
            time: LocalTime::utc(1_795_530_727),
            clock: ClockFormat::H24,
            battery: Some(HeadsetBattery {
                level: 0.82,
                charging: false,
            }),
            clip: None,
        }
    }
}

/// Where each picture is in the atlas; `battery` is `None` without a
/// reading (the drop is then not drawn, plan §5.4 spirit: never invent).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FaceLayout {
    pub face: Rect,
    pub battery: Option<Rect>,
    pub monitor: Rect,
    /// The «Clip» drop, only while clips are on.
    pub clip: Option<Rect>,
}

/// Paints the watch pictures of `appearance`.
pub(crate) fn paint(
    fonts: &mut Fonts,
    appearance: Appearance,
    content: &FaceContent,
) -> (Canvas, FaceLayout) {
    let (width, height) = ATLAS_SIZE;
    let mut canvas = Canvas::new(width, height);
    let theme = appearance.theme();
    let ink = appearance.on_liquid();

    // Face: the digits and the tiny date, sized like the liquid pill.
    let face = Rect::new(
        0.0,
        0.0,
        (FACE_SIZE.x * WATCH_PX_PER_M).round(),
        (FACE_SIZE.y * WATCH_PX_PER_M).round(),
    );
    let time = content.time.time_text(content.clock);
    let suffix = content.time.meridiem(content.clock);
    let gap = 6.0;
    let base_digits = if suffix.is_some() { 50.0 } else { 62.0 };
    let base_meridiem = 20.0;
    let max_width = face.w - 24.0;
    let mut digits = TextStyle::new(base_digits, Weight::Bold, ink).display();
    let mut meridiem = TextStyle::new(base_meridiem, Weight::Bold, ink).display();
    let mut time_width = fonts.measure(digits, &time);
    let mut suffix_width = suffix.map_or(0.0, |text| gap + fonts.measure(meridiem, text));
    let total_width = time_width + suffix_width;
    if total_width > max_width && total_width > 0.0 {
        let scale = (max_width / total_width).clamp(0.5, 1.0);
        digits.size = (base_digits * scale).floor().max(28.0);
        meridiem.size = (base_meridiem * scale).floor().max(14.0);
        time_width = fonts.measure(digits, &time);
        suffix_width = suffix.map_or(0.0, |text| gap + fonts.measure(meridiem, text));
    }
    let digits_box = Rect::new(face.x, face.y + 12.0, face.w, 66.0);
    let baseline =
        (digits_box.y + (digits_box.h + fonts.line_metrics(digits).cap_height) * 0.5).round();
    let x = (face.x + (face.w - time_width - suffix_width) * 0.5).round();
    let pen = fonts.draw(&mut canvas, digits, x, baseline, &time);
    if let Some(text) = suffix {
        fonts.draw(&mut canvas, meridiem, (pen + gap).round(), baseline, text);
    }
    let date = TextStyle::new(19.0, Weight::Medium, ink.with_alpha(200));
    fonts.draw_in(
        &mut canvas,
        date,
        Rect::new(face.x, face.y + 80.0, face.w, 24.0),
        Align::Center,
        &content.time.date_text(),
    );

    // Battery drop: level ring, percent, and a bolt while charging.
    let battery = content.battery.map(|battery| {
        let cell = Rect::new(0.0, CELLS_TOP, CELL, CELL);
        let center = cell.center();
        let radius = CONTENT_DIAMETER * 0.5 - 10.0;
        canvas.stroke_arc(center, radius, 5.0, 0.0, 1.0, ink.with_alpha(60));
        if battery.level > 0.0 {
            canvas.stroke_arc(
                center,
                radius,
                5.0,
                0.0,
                battery.level.clamp(0.0, 1.0),
                battery_color(&theme, battery.level),
            );
        }
        let percent = TextStyle::new(22.0, Weight::Bold, ink).display();
        let lift = if battery.charging { 5.0 } else { 0.0 };
        fonts.draw_in(
            &mut canvas,
            percent,
            Rect::new(cell.x, center.y - 14.0 - lift, cell.w, 28.0),
            Align::Center,
            &battery.percent().to_string(),
        );
        if battery.charging {
            draw_icon(
                &mut canvas,
                Icon::Bolt,
                Point::new(center.x, center.y + 15.0),
                14.0,
                battery_color(&theme, battery.level),
            );
        }
        cell
    });

    // Monitor drop.
    let monitor = Rect::new(CELL + 8.0, CELLS_TOP, CELL, CELL);
    draw_icon(&mut canvas, Icon::Monitor, monitor.center(), 46.0, ink);

    // Clip drop: the record icon, red while recording, a ring while saving.
    let clip = content.clip.map(|badge| {
        let cell = Rect::new(2.0 * (CELL + 8.0), CELLS_TOP, CELL, CELL);
        let center = cell.center();
        let color = if badge.recording { theme.danger } else { ink };
        draw_icon(&mut canvas, Icon::Clip, center, 44.0, color);
        if badge.saving {
            canvas.stroke_arc(center, CONTENT_DIAMETER * 0.5 - 6.0, 4.0, 0.0, 0.7, ink);
        }
        cell
    });

    (
        canvas,
        FaceLayout {
            face,
            battery,
            monitor,
            clip,
        },
    )
}

/// The newest watch atlas.
#[derive(Clone)]
pub(crate) struct WatchAtlas {
    pub image: Arc<OverlayImage>,
    pub layout: FaceLayout,
    /// Appearance it was painted in; the layer switches to it on arrival.
    pub appearance: Appearance,
}

/// Look of the face, changeable from Settings while the thread runs (BUB-8).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Style {
    appearance: Appearance,
    clock: ClockFormat,
    clip: Option<ClipBadge>,
}

struct State {
    atlas: Option<WatchAtlas>,
    style: Style,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    revision: AtomicU64,
}

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// XR-thread handle of the watch thread.
pub(crate) struct WatchFaceThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl WatchFaceThread {
    pub(crate) fn spawn(
        appearance: Appearance,
        clock: ClockFormat,
        battery: Option<BatterySource>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                atlas: None,
                style: Style {
                    appearance,
                    clock,
                    clip: None,
                },
                shutdown: false,
            }),
            wake: Condvar::new(),
            revision: AtomicU64::new(0),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("snailxr-watch".to_owned())
            .spawn(move || run(&thread_shared, battery))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Repaints the face in `appearance` with `clock` (Settings, BUB-8).
    pub(crate) fn set_style(&self, appearance: Appearance, clock: ClockFormat) {
        let mut state = lock(&self.shared);
        let style = Style {
            appearance,
            clock,
            clip: state.style.clip,
        };
        if state.style != style {
            state.style = style;
            self.shared.wake.notify_one();
        }
    }

    /// Shows (or hides) the «Clip» drop. Never waits: a busy painter gets
    /// the change on the next frame.
    pub(crate) fn set_clip(&self, clip: Option<ClipBadge>) {
        let Ok(mut state) = self.shared.state.try_lock() else {
            return;
        };
        if state.style.clip != clip {
            state.style.clip = clip;
            self.shared.wake.notify_one();
        }
    }

    /// Newest atlas; `None` before the first one or while it is published.
    #[cfg(test)]
    pub(crate) fn latest(&self) -> Option<WatchAtlas> {
        self.shared.state.try_lock().ok()?.atlas.clone()
    }

    /// Newest atlas only if its revision is greater than `seen` (lock-free fast
    /// path on idle XR frames).
    pub(crate) fn latest_since(&self, seen: u64) -> Option<WatchAtlas> {
        if self.shared.revision.load(Ordering::Acquire) <= seen {
            return None;
        }
        self.shared.state.try_lock().ok()?.atlas.clone()
    }
}

impl Drop for WatchFaceThread {
    fn drop(&mut self) {
        lock(&self.shared).shutdown = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                log::error!("SnailXR watch thread panicked");
            }
        }
    }
}

fn run(shared: &Shared, source: Option<BatterySource>) {
    let mut reader = source.map(BatterySource::open);
    let mut style = lock(shared).style;
    let mut fonts = match Fonts::with_set(style.appearance.font_category().set()) {
        Ok(fonts) => fonts,
        Err(error) => {
            log::error!("SnailXR watch disabled: embedded fonts failed to load: {error}");
            return;
        }
    };
    let mut battery = None;
    let mut next_battery = Instant::now();
    let mut painted: Option<(Appearance, FaceContent)> = None;
    let mut revision = 0_u64;
    loop {
        let wanted = lock(shared).style;
        if wanted.appearance != style.appearance {
            match Fonts::with_set(wanted.appearance.font_category().set()) {
                Ok(next) => fonts = next,
                Err(error) => {
                    log::error!("SnailXR watch: fonts of {:?}: {error}", wanted.appearance)
                }
            }
        }
        style = wanted;
        if Instant::now() >= next_battery {
            let read = reader.as_mut().and_then(BatteryReader::read);
            if let (None, Some(reading)) = (battery, read) {
                log::info!(
                    "SnailXR watch: headset battery {}% charging={}",
                    reading.percent(),
                    reading.charging
                );
            }
            battery = read;
            next_battery = Instant::now() + BATTERY_POLL;
        }
        let time = LocalTime::now();
        let content = FaceContent {
            time,
            clock: style.clock,
            battery,
            clip: style.clip,
        };
        let appearance = style.appearance;
        let same = painted.is_some_and(|(painted_in, painted)| {
            painted_in == appearance && painted.looks_like(&content)
        });
        if !same {
            let (canvas, layout) = paint(&mut fonts, appearance, &content);
            revision += 1;
            let image = Arc::new(OverlayImage {
                width: ATLAS_SIZE.0,
                height: ATLAS_SIZE.1,
                revision,
                rgba: canvas.as_bytes().to_vec(),
            });
            lock(shared).atlas = Some(WatchAtlas {
                image,
                layout,
                appearance,
            });
            shared.revision.store(revision, Ordering::Release);
            painted = Some((appearance, content));
        }
        // Wake at the next minute (a little after, so the clock has turned)
        // or at the next battery read, whichever comes first.
        let subsec_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::from(d.subsec_millis()));
        let elapsed_ms = u64::from(time.second.min(59)) * 1_000 + subsec_ms;
        let to_minute = Duration::from_millis(60_050_u64.saturating_sub(elapsed_ms).max(50));
        let wait = to_minute.min(next_battery.saturating_duration_since(Instant::now()));
        let state = lock(shared);
        if state.shutdown {
            return;
        }
        if state.style != style {
            // Changed while painting: its wake-up came before this wait.
            continue;
        }
        let (state, _) = shared
            .wake
            .wait_timeout(state, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.shutdown {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snail_ui::canvas_hash;

    fn ink(canvas: &Canvas, rect: Rect) -> usize {
        let mut count = 0;
        for y in rect.y as u32..rect.bottom() as u32 {
            for x in rect.x as u32..rect.right() as u32 {
                if canvas.pixel(x, y)[3] > 0 {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn atlas_holds_face_battery_and_monitor_inside_their_cells() {
        let mut fonts = Fonts::with_set(Appearance::Nacar.font_category().set()).unwrap();
        let (canvas, layout) = paint(&mut fonts, Appearance::Nacar, &FaceContent::sample());
        let (width, height) = ATLAS_SIZE;
        for rect in [layout.face, layout.battery.unwrap(), layout.monitor] {
            assert!(rect.right() <= width as f32 && rect.bottom() <= height as f32);
            assert!(ink(&canvas, rect) > 200, "{rect:?} has content");
        }
        assert_eq!(layout.face.w, 216.0);
        assert_eq!(layout.face.h, 120.0);
        // Nothing painted outside the cells.
        let total = ink(&canvas, Rect::new(0.0, 0.0, width as f32, height as f32));
        let cells: usize = [layout.face, layout.battery.unwrap(), layout.monitor]
            .iter()
            .map(|rect| ink(&canvas, *rect))
            .sum();
        assert_eq!(total, cells);
    }

    #[test]
    fn twelve_hour_worst_case_strings_fit_inside_face_in_all_appearances() {
        let worst_times = [
            LocalTime {
                year: 2026,
                month: 12,
                day: 28,
                hour: 10,
                minute: 0,
                second: 0,
            },
            LocalTime {
                year: 2026,
                month: 12,
                day: 28,
                hour: 0,
                minute: 0,
                second: 0,
            },
            LocalTime {
                year: 2026,
                month: 12,
                day: 28,
                hour: 12,
                minute: 58,
                second: 0,
            },
            LocalTime {
                year: 2026,
                month: 12,
                day: 28,
                hour: 22,
                minute: 0,
                second: 0,
            },
        ];
        for appearance in Appearance::ALL {
            let mut fonts = Fonts::with_set(appearance.font_category().set()).unwrap();
            for time in worst_times {
                for clock in [ClockFormat::H12, ClockFormat::H24] {
                    let content = FaceContent {
                        time,
                        clock,
                        battery: Some(HeadsetBattery {
                            level: 1.0,
                            charging: true,
                        }),
                        clip: Some(ClipBadge {
                            recording: true,
                            saving: true,
                        }),
                    };
                    let (canvas, layout) = paint(&mut fonts, appearance, &content);
                    // No ink in the 6 px left/right safety margin of the face pill.
                    let left_margin = Rect::new(0.0, 0.0, 6.0, layout.face.h);
                    let right_margin = Rect::new(layout.face.w - 6.0, 0.0, 6.0, layout.face.h);
                    assert_eq!(
                        ink(&canvas, left_margin),
                        0,
                        "{appearance:?} {clock:?} {:?} clipped left",
                        time.time_text(clock)
                    );
                    assert_eq!(
                        ink(&canvas, right_margin),
                        0,
                        "{appearance:?} {clock:?} {:?} clipped right",
                        time.time_text(clock)
                    );
                    let total = ink(
                        &canvas,
                        Rect::new(0.0, 0.0, ATLAS_SIZE.0 as f32, ATLAS_SIZE.1 as f32),
                    );
                    let cells: usize = [
                        layout.face,
                        layout.battery.unwrap(),
                        layout.monitor,
                        layout.clip.unwrap(),
                    ]
                    .iter()
                        .map(|rect| ink(&canvas, *rect))
                        .sum();
                    assert_eq!(total, cells, "{appearance:?} {clock:?} leaked outside cells");
                }
            }
        }
    }

    #[test]
    fn face_changes_with_the_minute_format_and_battery_only() {
        let mut fonts = Fonts::with_set(Appearance::Nacar.font_category().set()).unwrap();
        let sample = FaceContent::sample();
        let hash = |fonts: &mut Fonts, content: &FaceContent| {
            canvas_hash(&paint(fonts, Appearance::Nacar, content).0)
        };
        let base = hash(&mut fonts, &sample);
        let later_second = FaceContent {
            time: LocalTime {
                second: 50,
                ..sample.time
            },
            ..sample
        };
        assert!(sample.looks_like(&later_second));
        assert_eq!(base, hash(&mut fonts, &later_second));

        let next_minute = FaceContent {
            time: LocalTime::utc(1_795_530_727 + 60),
            ..sample
        };
        let twelve = FaceContent {
            clock: ClockFormat::H12,
            ..sample
        };
        let charging = FaceContent {
            battery: Some(HeadsetBattery {
                level: 0.82,
                charging: true,
            }),
            ..sample
        };
        let unknown = FaceContent {
            battery: None,
            ..sample
        };
        for other in [next_minute, twelve, charging, unknown] {
            assert!(!sample.looks_like(&other));
            assert_ne!(base, hash(&mut fonts, &other), "{other:?}");
        }
        assert!(paint(&mut fonts, Appearance::Nacar, &unknown)
            .1
            .battery
            .is_none());
    }

    #[test]
    fn thread_publishes_an_atlas_and_stops() {
        let thread = WatchFaceThread::spawn(Appearance::Nacar, ClockFormat::H24, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let atlas = loop {
            if let Some(atlas) = thread.latest() {
                break atlas;
            }
            assert!(Instant::now() < deadline, "no atlas");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(atlas.image.revision, 1);
        assert_eq!(
            atlas.image.rgba.len(),
            (ATLAS_SIZE.0 * ATLAS_SIZE.1 * 4) as usize
        );
        assert!(atlas.layout.battery.is_none(), "no battery on the PC");
        assert_eq!(atlas.appearance, Appearance::Nacar);

        // Settings change the look right away, not at the next minute.
        thread.set_style(Appearance::PinkBubblegum, ClockFormat::H12);
        let deadline = Instant::now() + Duration::from_secs(5);
        let repainted = loop {
            if let Some(atlas) = thread.latest_since(1) {
                break atlas;
            }
            assert!(Instant::now() < deadline, "no repaint");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(repainted.appearance, Appearance::PinkBubblegum);
        assert_ne!(repainted.image.rgba, atlas.image.rgba);
        drop(thread);
    }
}
