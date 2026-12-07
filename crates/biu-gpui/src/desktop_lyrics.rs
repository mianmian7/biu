//! Transparent, borderless, always-on-top desktop lyrics window with karaoke
//! highlight, a hover toolbar and OS-level click-through when locked.

use crate::player_bar::{icon, is_playing};
use crate::state::AppState;
use crate::theme::parse_hex_hsla;
use biu_core::LyricLine;
use biu_core::lyrics::{active_line_index, word_progress};
use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme;
use gpui_kit::prelude::*;
use gpui_kit::*;

pub const DESKTOP_LYRICS_TITLE: &str = "Biu 桌面歌词";
pub const DESKTOP_LYRICS_WIDTH: f32 = 720.0;
pub const DESKTOP_LYRICS_MIN_HEIGHT: f32 = 118.0;
pub const FONT_MIN: u32 = 18;
pub const FONT_MAX: u32 = 64;

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Fraction (0..=1) of `line` already sung at `pos`, weighted by characters.
pub fn line_progress(line: &LyricLine, next_start: Option<f64>, pos: f64) -> f64 {
    if !pos.is_finite() || pos < line.start_secs {
        return 0.0;
    }
    if !line.words.is_empty() {
        let total: usize = line.words.iter().map(|w| w.text.chars().count()).sum();
        if total > 0 {
            let played: f64 = line
                .words
                .iter()
                .map(|w| w.text.chars().count() as f64 * word_progress(w, pos))
                .sum();
            return (played / total as f64).clamp(0.0, 1.0);
        }
    }
    let end = line
        .duration_secs
        .filter(|d| *d > 0.0)
        .map(|d| line.start_secs + d)
        .or(next_start.filter(|n| *n > line.start_secs))
        .unwrap_or(line.start_secs + 5.0);
    let span = (end - line.start_secs).max(0.001);
    ((pos - line.start_secs) / span).clamp(0.0, 1.0)
}

/// Where the karaoke wipe sits inside `line.text`: the wipe edge is at
/// `lerp(x(start), x(end), fraction)` in shaped-text pixels, so the whole line
/// sweeps continuously instead of snapping glyph by glyph.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SungSpan {
    pub start: usize,
    pub end: usize,
    pub fraction: f64,
}

impl SungSpan {
    fn whole(len: usize, fraction: f64) -> Self {
        Self {
            start: 0,
            end: len,
            fraction: fraction.clamp(0.0, 1.0),
        }
    }
}

/// Byte ranges of each timed word inside `text`. Each range starts where the
/// previous word ended, so inter-word spaces are wiped together with the next
/// word and the edge never jumps. Returns `None` if the words do not match.
fn word_ranges(text: &str, line: &LyricLine) -> Option<Vec<(usize, usize)>> {
    let mut cursor = 0;
    let mut ranges = Vec::with_capacity(line.words.len());
    for w in &line.words {
        let needle = w.text.trim();
        if needle.is_empty() {
            ranges.push((cursor, cursor));
            continue;
        }
        let at = cursor + text.get(cursor..)?.find(needle)?;
        let end = at + needle.len();
        ranges.push((cursor, end));
        cursor = end;
    }
    Some(ranges)
}

pub fn sung_span(text: &str, line: &LyricLine, next_start: Option<f64>, pos: f64) -> SungSpan {
    if !pos.is_finite() || pos < line.start_secs {
        return SungSpan::whole(text.len(), 0.0);
    }
    if !line.words.is_empty()
        && let Some(ranges) = word_ranges(text, line)
    {
        let mut span = SungSpan {
            start: 0,
            end: 0,
            fraction: 0.0,
        };
        for (w, &(start, end)) in line.words.iter().zip(&ranges) {
            if pos < w.start_secs {
                break;
            }
            let p = word_progress(w, pos);
            if p < 1.0 {
                return SungSpan {
                    start,
                    end,
                    fraction: p,
                };
            }
            span = SungSpan {
                start: end,
                end,
                fraction: 0.0,
            };
        }
        if line
            .words
            .last()
            .is_some_and(|w| word_progress(w, pos) >= 1.0)
        {
            return SungSpan::whole(text.len(), 1.0);
        }
        return span;
    }
    SungSpan::whole(text.len(), line_progress(line, next_start, pos))
}

/// Playback clock that advances every frame between the ~100 ms engine samples
/// and slews (never steps backwards) toward the reported position.
#[derive(Debug, Clone, Copy, Default)]
pub struct LyricClock {
    sample: f64,
    sample_at: Option<std::time::Instant>,
    shown: f64,
    shown_at: Option<std::time::Instant>,
}

impl LyricClock {
    const SNAP_SECS: f64 = 0.35;
    const SLEW_PER_SEC: f64 = 6.0;

    pub fn tick(&mut self, raw: f64, playing: bool, now: std::time::Instant) -> f64 {
        if !playing || !raw.is_finite() {
            *self = Self {
                sample: raw,
                sample_at: Some(now),
                shown: raw,
                shown_at: Some(now),
            };
            return raw;
        }
        if raw != self.sample || self.sample_at.is_none() {
            self.sample = raw;
            self.sample_at = Some(now);
        }
        let since = |t: Option<std::time::Instant>| {
            t.map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64())
        };
        // Cap extrapolation so a stalled engine (buffering) does not run away.
        let predicted = self.sample + since(self.sample_at).min(0.5);
        let dt = since(self.shown_at).min(0.25);
        let advanced = self.shown + dt;
        let err = predicted - advanced;
        self.shown = if self.shown_at.is_none() || err.abs() > Self::SNAP_SECS {
            predicted
        } else {
            (advanced + err * (dt * Self::SLEW_PER_SEC).min(1.0)).max(self.shown)
        };
        self.shown_at = Some(now);
        self.shown
    }
}

pub fn window_height_for(font: u32, double: bool, translation: bool) -> f32 {
    let f = font as f32;
    let mut h = 20.0 + f * 1.3;
    if translation {
        h += f * 0.5 * 1.35;
    }
    if double {
        h += f * 0.72 * 1.3;
    }
    h.max(DESKTOP_LYRICS_MIN_HEIGHT).ceil()
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const WS_EX_TRANSPARENT_BITS: isize = 0x0000_0020;
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
const WS_EX_LAYERED_BITS: isize = 0x0008_0000;

/// Windows extended style for click-through: locked windows get
/// `WS_EX_TRANSPARENT | WS_EX_LAYERED`; unlocking only drops `WS_EX_TRANSPARENT`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn click_through_ex_style(ex: isize, locked: bool) -> isize {
    if locked {
        ex | WS_EX_TRANSPARENT_BITS | WS_EX_LAYERED_BITS
    } else {
        ex & !WS_EX_TRANSPARENT_BITS
    }
}

// ---------------------------------------------------------------------------
// Native window configuration & click-through
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn configure_native_window(locked: bool) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindowStyleMask};
    use objc2_foundation::NSString;
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();
    let mut applied = false;
    for i in 0..windows.count() {
        let w = windows.objectAtIndex(i);
        if w.title().to_string() == DESKTOP_LYRICS_TITLE {
            // Strip `Titled` so macOS does not draw a window bezel/border around
            // the transparent overlay, while keeping `NonactivatingPanel`.
            let mask = w.styleMask();
            if mask.contains(NSWindowStyleMask::Titled) {
                w.setStyleMask(mask & !NSWindowStyleMask::Titled);
                // Re-assert title so future lookups by title remain reliable
                // across macOS versions after changing styleMask.
                w.setTitle(&NSString::from_str(DESKTOP_LYRICS_TITLE));
            }
            w.setHasShadow(false);
            w.setIgnoresMouseEvents(locked);
            tracing::debug!(
                opaque = w.isOpaque(),
                has_shadow = w.hasShadow(),
                titled = w.styleMask().contains(NSWindowStyleMask::Titled),
                ignores_mouse_events = w.ignoresMouseEvents(),
                title = %w.title(),
                "configured native desktop lyrics window"
            );
            applied = true;
        }
    }
    applied
}

#[cfg(target_os = "macos")]
fn apply_native_click_through(locked: bool) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();
    let mut applied = false;
    for i in 0..windows.count() {
        let w = windows.objectAtIndex(i);
        if w.title().to_string() == DESKTOP_LYRICS_TITLE {
            w.setIgnoresMouseEvents(locked);
            tracing::debug!(
                ignores_mouse_events = w.ignoresMouseEvents(),
                "updated desktop lyrics click-through"
            );
            applied = true;
        }
    }
    applied
}

#[cfg(target_os = "windows")]
fn configure_native_window(locked: bool) -> bool {
    apply_native_click_through(locked)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn configure_native_window(locked: bool) -> bool {
    apply_native_click_through(locked)
}

#[cfg(target_os = "windows")]
fn apply_native_click_through(locked: bool) -> bool {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GWL_EXSTYLE, GetWindowLongPtrW, LWA_ALPHA, SetLayeredWindowAttributes,
        SetWindowLongPtrW,
    };
    use windows::core::PCWSTR;
    let wide: Vec<u16> = DESKTOP_LYRICS_TITLE.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) else {
            return false;
        };
        if hwnd.is_invalid() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = click_through_ex_style(ex, locked);
        if next != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
        if ex & WS_EX_LAYERED_BITS == 0 && next & WS_EX_LAYERED_BITS != 0 {
            // A freshly layered window is invisible until its attributes are set.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
    }
    true
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn apply_native_click_through(_locked: bool) -> bool {
    false
}

/// Persist the lock flag and apply OS click-through to the open window.
pub fn set_desktop_lyrics_locked(state: &Entity<AppState>, locked: bool, cx: &mut App) {
    state.update(cx, |s, cx| {
        s.update_settings(|st| st.desktop_lyrics_locked = locked, cx);
        let msg = if locked {
            "桌面歌词已锁定（可在托盘菜单或设置解锁）"
        } else {
            "桌面歌词已解锁"
        };
        s.show_toast(msg, false, cx);
    });
    if state.read(cx).windows.desktop_lyrics.is_some() && !apply_native_click_through(locked) {
        tracing::debug!("desktop lyrics click-through not applied on this platform");
    }
}

// ---------------------------------------------------------------------------
// Window lifecycle
// ---------------------------------------------------------------------------

pub fn open_or_toggle_desktop_lyrics(state: Entity<AppState>, cx: &mut App) {
    if let Some(handle) = state.read(cx).windows.desktop_lyrics {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        state.update(cx, |s, cx| {
            s.windows.desktop_lyrics = None;
            s.update_settings(|st| st.show_desktop_lyrics = false, cx);
        });
        return;
    }

    let (font, double, translation) = {
        let s = &state.read(cx).settings;
        (
            s.desktop_lyrics_font_size.clamp(FONT_MIN, FONT_MAX),
            s.desktop_lyrics_style.layout == "double",
            s.desktop_lyrics_style.show_translation,
        )
    };
    let w = DESKTOP_LYRICS_WIDTH;
    let h = window_height_for(font, double, translation);
    let display = cx.primary_display();
    let bounds = match display.as_ref() {
        Some(d) => {
            let db = d.bounds();
            let x = db.origin.x + (db.size.width - px(w)) / 2.0;
            let y = db.origin.y + db.size.height - px(h) - px(96.0);
            Bounds::new(point(x, y), size(px(w), px(h)))
        }
        None => Bounds::centered(None, size(px(w), px(h)), cx),
    };

    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        kind: WindowKind::PopUp,
        focus: false,
        show: true,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        display_id: display.as_ref().map(|d| d.id()),
        app_id: Some("com.biu.wood3n".into()),
        ..Default::default()
    };

    let st = state.clone();
    // Open directly via `cx.open_window` instead of `gpui_kit::open_window` so
    // `gpui_component`'s Root plugin does not paint an opaque theme background
    // or window border over the transparent desktop lyrics surface.
    match cx.open_window(opts, move |window, cx| {
        window.set_window_title(DESKTOP_LYRICS_TITLE);
        window.set_rem_size(cx.theme().font_size);
        cx.new(|cx| DesktopLyricsWindow::new(st, window, cx))
    }) {
        Ok(handle) => {
            state.update(cx, |s, cx| {
                s.windows.desktop_lyrics = Some(handle.into());
                if !s.settings.show_desktop_lyrics {
                    s.update_settings(|st| st.show_desktop_lyrics = true, cx);
                }
                cx.notify();
            });
            // Run on the main thread outside `App`'s mutable borrow because
            // updating `NSWindow.styleMask` synchronously triggers AppKit's
            // `windowDidResize:` callback. Read the latest lock state in case
            // it toggled before this task ran.
            let weak = state.downgrade();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let locked = cx.update(|cx| {
                    weak.upgrade()
                        .map(|s| s.read(cx).settings.desktop_lyrics_locked)
                });
                if let Some(locked) = locked {
                    configure_native_window(locked);
                }
            })
            .detach();
        }
        Err(err) => tracing::error!("failed to open desktop lyrics window: {err:#}"),
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct DesktopLyricsWindow {
    state: Entity<AppState>,
    hovered: bool,
    clock: LyricClock,
    _observe: Subscription,
}

impl DesktopLyricsWindow {
    pub fn new(state: Entity<AppState>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            hovered: false,
            clock: LyricClock::default(),
            _observe: observe,
        }
    }

    fn change_font(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let (font, double, translation) = {
            let s = &self.state.read(cx).settings;
            let f = (s.desktop_lyrics_font_size as i32 + delta)
                .clamp(FONT_MIN as i32, FONT_MAX as i32) as u32;
            (
                f,
                s.desktop_lyrics_style.layout == "double",
                s.desktop_lyrics_style.show_translation,
            )
        };
        self.state.update(cx, |s, cx| {
            s.update_settings(|st| st.desktop_lyrics_font_size = font, cx)
        });
        window.resize(size(
            px(DESKTOP_LYRICS_WIDTH),
            px(window_height_for(font, double, translation)),
        ));
    }
}

fn lerp_color(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (Rgba::from(a), Rgba::from(b));
    let mix = |x: f32, y: f32| x + (y - x) * t;
    Rgba {
        r: mix(a.r, b.r),
        g: mix(a.g, b.g),
        b: mix(a.b, b.b),
        a: mix(a.a, b.a),
    }
    .into()
}

#[derive(Clone)]
struct KaraokeLine {
    text: SharedString,
    font: Font,
    size: f32,
    align: TextAlign,
    span: SungSpan,
    played: Hsla,
    unplayed: Hsla,
    stroke: Hsla,
}

/// Paints the main lyric line and wipes `played` across it at sub-pixel
/// precision with a soft feathered edge.
fn karaoke_line(line: KaraokeLine) -> impl IntoElement {
    const FEATHER_SLICES: usize = 8;
    let line_height = px(line.size * 1.3);
    canvas(
        move |bounds, window, _| {
            let shape = |size: f32, color: Hsla| {
                let run = TextRun {
                    len: line.text.len(),
                    font: line.font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(line.text.clone(), px(size), &[run], None)
            };
            // Shrink overly long lines to fit instead of truncating them.
            let mut size = line.size;
            let natural = shape(size, line.unplayed).width();
            if natural > bounds.size.width && natural > px(0.0) {
                size = (size * (bounds.size.width / natural)).max(line.size * 0.5);
            }
            (size, line)
        },
        move |bounds, (size, line), window, cx| {
            let shape = |color: Hsla, window: &mut Window| {
                let run = TextRun {
                    len: line.text.len(),
                    font: line.font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(line.text.clone(), px(size), &[run], None)
            };
            let base = shape(line.unplayed, window);
            let width = base.width();
            let left = match line.align {
                TextAlign::Left => bounds.left(),
                TextAlign::Right => bounds.right() - width,
                TextAlign::Center => bounds.left() + (bounds.size.width - width) / 2.0,
            };
            let origin = point(
                left,
                bounds.top() + (bounds.size.height - line_height) / 2.0,
            );
            let _ = shape(line.stroke, window).paint(
                origin + point(px(1.5), px(1.5)),
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            let played = line.played;

            let (x0, x1) = (
                base.x_for_index(line.span.start),
                base.x_for_index(line.span.end),
            );
            let edge = f32::from(x0) + f32::from(x1 - x0) * line.span.fraction as f32;
            let w = f32::from(width).max(1.0);
            let feather = (size * 0.6).min(w);
            // Stretch the edge so 0 is fully unplayed and `w` fully played.
            let center = edge + feather * (edge / w - 0.5);
            let (top, bottom) = (bounds.top() - line_height, bounds.bottom() + line_height);
            let x_at = |x: f32| left + px(x);
            let mut paint_clip = |from: f32, to: f32, color: Hsla, window: &mut Window| {
                if to <= from {
                    return;
                }
                let mask = ContentMask {
                    bounds: Bounds::from_corners(point(x_at(from), top), point(x_at(to), bottom)),
                };
                window.with_content_mask(Some(mask), |window| {
                    let _ = shape(color, window).paint(
                        origin,
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                });
            };
            let (fa, fb) = (center - feather / 2.0, center + feather / 2.0);
            let pad = feather + 4.0;
            paint_clip(-pad, fa, played, window);
            let step = feather / FEATHER_SLICES as f32;
            for i in 0..FEATHER_SLICES {
                let t = (i as f32 + 0.5) / FEATHER_SLICES as f32;
                let from = fa + step * i as f32;
                paint_clip(
                    from,
                    from + step,
                    lerp_color(played, line.unplayed, t),
                    window,
                );
            }
            paint_clip(fb, w + pad, line.unplayed, window);
        },
    )
    .w_full()
    .h(line_height)
}

fn toolbar_button(id: &'static str, name: IconName) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(26.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(|s| s.bg(hsla(0.0, 0.0, 1.0, 0.18)))
        .child(icon(name, 14.0, hsla(0.0, 0.0, 1.0, 0.92)))
}

impl Render for DesktopLyricsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(cx.theme().font_size);
        let font_family = cx.theme().font_family.clone();
        let s = self.state.read(cx);
        let style = &s.settings.desktop_lyrics_style;
        let font = s
            .settings
            .desktop_lyrics_font_size
            .clamp(FONT_MIN, FONT_MAX) as f32;
        let locked = s.settings.desktop_lyrics_locked;
        if locked {
            self.hovered = false;
        }
        #[cfg(not(target_os = "macos"))]
        if !window.is_window_hovered() {
            self.hovered = false;
        }
        let played_color =
            parse_hex_hsla(&style.played_color).unwrap_or_else(|| rgb(0x1ed760).into());
        let unplayed_color = parse_hex_hsla(&style.unplayed_color).unwrap_or_else(gpui_kit::white);
        let stroke_color = parse_hex_hsla(&style.stroke_color)
            .unwrap_or_else(gpui_kit::black)
            .opacity(0.55);
        let karaoke = style.karaoke;
        let double = style.layout == "double";
        let show_translation = style.show_translation;
        let show_romaji = style.show_romaji;
        let align = style.align.clone();
        let playing = is_playing(s.snapshot.state);
        let raw_pos = (s.snapshot.position_secs - s.lyrics_offset_secs).max(0.0);
        let pos = self.clock.tick(raw_pos, playing, std::time::Instant::now());
        let lines = &s.lyrics.lines;
        let idx = active_line_index(lines, pos);
        if playing && karaoke && !lines.is_empty() {
            window.request_animation_frame();
        }

        let (main_text, main_span, tr_text, ro_text, next_text) =
            match idx.and_then(|i| lines.get(i)) {
                Some(line) => {
                    let next_start = idx.and_then(|i| lines.get(i + 1)).map(|l| l.start_secs);
                    let tr = show_translation
                        .then(|| line.translation.clone())
                        .flatten()
                        .filter(|t| !t.trim().is_empty());
                    let ro = show_romaji
                        .then(|| line.romaji.clone())
                        .flatten()
                        .filter(|t| !t.trim().is_empty());
                    let next = idx
                        .and_then(|i| lines.get(i + 1))
                        .map(|l| l.text.clone())
                        .filter(|t| !t.trim().is_empty());
                    (
                        line.text.clone(),
                        Some(sung_span(&line.text, line, next_start, pos)),
                        tr,
                        ro,
                        next,
                    )
                }
                None => {
                    let fallback = s
                        .current_track()
                        .map(|t| {
                            if t.artist.is_empty() {
                                t.title.clone()
                            } else {
                                format!("{} - {}", t.title, t.artist)
                            }
                        })
                        .unwrap_or_else(|| "Biu 桌面歌词".to_string());
                    let next = lines.first().map(|l| l.text.clone());
                    (fallback, None, None, None, next)
                }
            };

        let (main_text, main_span) = if main_text.trim().is_empty() {
            ("♪".to_string(), None)
        } else {
            (main_text, main_span)
        };
        let main_len = main_text.len();
        let main_line = karaoke_line(KaraokeLine {
            text: main_text.into(),
            font: Font {
                weight: FontWeight::BOLD,
                ..gpui_kit::font(font_family.clone())
            },
            size: font,
            align: match align.as_str() {
                "left" => TextAlign::Left,
                "right" => TextAlign::Right,
                _ => TextAlign::Center,
            },
            span: match (karaoke, main_span) {
                (false, _) => SungSpan::whole(main_len, 1.0),
                (true, span) => span.unwrap_or(SungSpan::whole(main_len, 0.0)),
            },
            played: played_color,
            unplayed: unplayed_color,
            stroke: stroke_color,
        });

        let aligned = |d: Div| match align.as_str() {
            "left" => d.text_left(),
            "right" => d.text_right(),
            _ => d.text_center(),
        };

        let text_layer =
            |content: AnyElement, color: Hsla, size_px: f32, weight: FontWeight, shadow: String| {
                // Two-layer pseudo-stroke keeps lyrics legible on any wallpaper.
                div()
                    .relative()
                    .w_full()
                    .child(
                        aligned(div().absolute().top(px(1.5)).left(px(1.5)).w_full())
                            .text_size(px(size_px))
                            .font_weight(weight)
                            .text_color(stroke_color)
                            .truncate()
                            .child(shadow),
                    )
                    .child(
                        aligned(div().relative().w_full())
                            .text_size(px(size_px))
                            .font_weight(weight)
                            .text_color(color)
                            .truncate()
                            .child(content),
                    )
            };

        let hover_ui = self.hovered && !locked;

        let content = div()
            .id("dl-content")
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(2.0))
            .px_5()
            .child(main_line)
            .when_some(tr_text, |d, sub| {
                d.child(text_layer(
                    sub.clone().into_any_element(),
                    unplayed_color.opacity(0.88),
                    font * 0.5,
                    FontWeight::MEDIUM,
                    sub,
                ))
            })
            .when_some(ro_text, |d, ro| {
                d.child(text_layer(
                    ro.clone().into_any_element(),
                    unplayed_color.opacity(0.72),
                    font * 0.44,
                    FontWeight::NORMAL,
                    ro,
                ))
            })
            .when(double, |d| {
                d.when_some(next_text, |d, next| {
                    d.child(text_layer(
                        next.clone().into_any_element(),
                        unplayed_color.opacity(0.6),
                        font * 0.72,
                        FontWeight::SEMIBOLD,
                        next,
                    ))
                })
            });

        let st = self.state.clone();
        let toolbar = div()
            .absolute()
            .top(px(6.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .id("dl-toolbar")
                    // Stop left mouse-down from bubbling to `#desktop-lyrics`'s
                    // `start_window_move` without using `.occlude()`, which would
                    // occlude the parent hitbox and cause hover flicker.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded(px(10.0))
                    .bg(hsla(0.0, 0.0, 0.08, 0.78))
                    .border_1()
                    .border_color(hsla(0.0, 0.0, 1.0, 0.12))
                    .child(toolbar_button("dl-prev", IconName::SkipBack).on_click({
                        let st = st.clone();
                        move |_, _, cx| st.update(cx, |s, cx| s.prev_track(cx))
                    }))
                    .child(
                        toolbar_button(
                            "dl-play",
                            if playing {
                                IconName::Pause
                            } else {
                                IconName::Play
                            },
                        )
                        .on_click({
                            let st = st.clone();
                            move |_, _, cx| st.update(cx, |s, cx| s.toggle_play(cx))
                        }),
                    )
                    .child(toolbar_button("dl-next", IconName::SkipForward).on_click({
                        let st = st.clone();
                        move |_, _, cx| st.update(cx, |s, cx| s.next_track(false, cx))
                    }))
                    .child(
                        div()
                            .w(px(1.0))
                            .h(px(14.0))
                            .mx_1()
                            .bg(hsla(0.0, 0.0, 1.0, 0.2)),
                    )
                    .child(
                        toolbar_button("dl-font-dec", IconName::AArrowDown).on_click(
                            cx.listener(|this, _, window, cx| this.change_font(-2, window, cx)),
                        ),
                    )
                    .child(toolbar_button("dl-font-inc", IconName::AArrowUp).on_click(
                        cx.listener(|this, _, window, cx| this.change_font(2, window, cx)),
                    ))
                    .child(
                        div()
                            .id("dl-layout")
                            .h(px(26.0))
                            .px_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if double {
                                played_color
                            } else {
                                hsla(0.0, 0.0, 1.0, 0.78)
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(hsla(0.0, 0.0, 1.0, 0.18)))
                            .child(if double { "双" } else { "单" })
                            .on_click({
                                let st = st.clone();
                                move |_, _, cx| {
                                    st.update(cx, |s, cx| {
                                        s.update_settings(
                                            |st| {
                                                st.desktop_lyrics_style.layout =
                                                    if st.desktop_lyrics_style.layout == "double" {
                                                        "single".into()
                                                    } else {
                                                        "double".into()
                                                    };
                                            },
                                            cx,
                                        )
                                    })
                                }
                            }),
                    )
                    .child(
                        div()
                            .id("dl-tr")
                            .h(px(26.0))
                            .px_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if show_translation {
                                played_color
                            } else {
                                hsla(0.0, 0.0, 1.0, 0.55)
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(hsla(0.0, 0.0, 1.0, 0.18)))
                            .child("译")
                            .on_click({
                                let st = st.clone();
                                move |_, _, cx| {
                                    st.update(cx, |s, cx| {
                                        s.update_settings(
                                            |st| {
                                                st.desktop_lyrics_style.show_translation =
                                                    !st.desktop_lyrics_style.show_translation;
                                            },
                                            cx,
                                        )
                                    })
                                }
                            }),
                    )
                    .child(
                        div()
                            .id("dl-ro")
                            .h(px(26.0))
                            .px_1p5()
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if show_romaji {
                                played_color
                            } else {
                                hsla(0.0, 0.0, 1.0, 0.55)
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(hsla(0.0, 0.0, 1.0, 0.18)))
                            .child("音")
                            .on_click({
                                let st = st.clone();
                                move |_, _, cx| {
                                    st.update(cx, |s, cx| {
                                        s.update_settings(
                                            |st| {
                                                st.desktop_lyrics_style.show_romaji =
                                                    !st.desktop_lyrics_style.show_romaji;
                                            },
                                            cx,
                                        )
                                    })
                                }
                            }),
                    )
                    .child(toolbar_button("dl-lock", IconName::Lock).on_click({
                        let st = st.clone();
                        move |_, _, cx| set_desktop_lyrics_locked(&st, true, cx)
                    }))
                    .child(toolbar_button("dl-close", IconName::X).on_click({
                        let st = st.clone();
                        move |_, _, cx| {
                            let st = st.clone();
                            cx.defer(move |cx| open_or_toggle_desktop_lyrics(st, cx));
                        }
                    })),
            );

        let view = cx.entity().downgrade();
        // Track window exit via `MouseExitEvent` directly instead of `div.on_hover`:
        // GPUI does not clear `window.mouse_position` on `MouseExited`, so `on_hover`'s
        // prepaint hit-test re-fires `hovered = true` on the very next playback frame.
        let hover_exit_watcher = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let view = view.clone();
                window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        let _ = view.update(cx, |this, cx| {
                            if this.hovered {
                                this.hovered = false;
                                cx.notify();
                            }
                        });
                    }
                });
            },
        )
        .absolute()
        .size_0();

        div()
            .id("desktop-lyrics")
            .font_family(font_family)
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .rounded(px(16.0))
            .when(hover_ui, |d| d.bg(hsla(0.0, 0.0, 0.05, 0.5)))
            .when(!locked, |d| {
                d.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
            })
            .on_mouse_move(cx.listener(|this, _, _, cx| {
                if !this.state.read(cx).settings.desktop_lyrics_locked && !this.hovered {
                    this.hovered = true;
                    cx.notify();
                }
            }))
            .child(hover_exit_watcher)
            .child(content)
            .when(hover_ui, |d| d.child(toolbar))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biu_core::LyricWord;
    use core::prelude::v1::test;

    fn line(start: f64, text: &str) -> LyricLine {
        LyricLine {
            start_secs: start,
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn line_progress_uses_next_line_start() {
        let l = line(10.0, "hello");
        assert_eq!(line_progress(&l, Some(14.0), 9.0), 0.0);
        assert!((line_progress(&l, Some(14.0), 12.0) - 0.5).abs() < 1e-9);
        assert_eq!(line_progress(&l, Some(14.0), 20.0), 1.0);
        assert!((line_progress(&l, None, 12.5) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn line_progress_prefers_word_timing() {
        let mut l = line(0.0, "ab cd");
        l.words = vec![
            LyricWord {
                start_secs: 0.0,
                duration_secs: 1.0,
                text: "ab".into(),
            },
            LyricWord {
                start_secs: 1.0,
                duration_secs: 1.0,
                text: "cd".into(),
            },
        ];
        assert!((line_progress(&l, Some(10.0), 1.0) - 0.5).abs() < 1e-9);
        assert!((line_progress(&l, Some(10.0), 1.5) - 0.75).abs() < 1e-9);
    }

    fn timed(start: f64, words: &[(&str, f64, f64)]) -> LyricLine {
        let mut l = line(start, "");
        l.words = words
            .iter()
            .map(|(t, s, d)| LyricWord {
                start_secs: *s,
                duration_secs: *d,
                text: (*t).into(),
            })
            .collect();
        l.text = l.words.iter().map(|w| w.text.as_str()).collect::<String>();
        l.text = l.text.trim().to_owned();
        l
    }

    #[test]
    fn sung_span_tracks_word_inside_line() {
        let l = timed(0.0, &[("hello", 0.0, 1.0), (" world", 1.5, 1.0)]);
        let t = l.text.clone();
        let at = |pos| sung_span(&t, &l, None, pos);
        assert_eq!(
            at(-1.0),
            SungSpan {
                start: 0,
                end: t.len(),
                fraction: 0.0
            }
        );
        assert_eq!(
            at(0.5),
            SungSpan {
                start: 0,
                end: 5,
                fraction: 0.5
            }
        );
        // Gap between words: edge holds at the end of "hello".
        assert_eq!(
            at(1.2),
            SungSpan {
                start: 5,
                end: 5,
                fraction: 0.0
            }
        );
        // The next span starts where the previous ended (space included).
        assert_eq!(
            at(2.0),
            SungSpan {
                start: 5,
                end: 11,
                fraction: 0.5
            }
        );
        assert_eq!(
            at(9.0),
            SungSpan {
                start: 0,
                end: t.len(),
                fraction: 1.0
            }
        );
    }

    #[test]
    fn sung_span_falls_back_to_whole_line_sweep() {
        let l = line(10.0, "你好世界");
        let span = sung_span(&l.text, &l, Some(14.0), 11.0);
        assert_eq!((span.start, span.end), (0, l.text.len()));
        assert!((span.fraction - 0.25).abs() < 1e-9);

        // Mismatched word text degrades to a char-weighted whole-line sweep.
        let mut odd = timed(0.0, &[("ab", 0.0, 1.0), ("cd", 1.0, 1.0)]);
        odd.text = "xyz".into();
        let span = sung_span(&odd.text, &odd, None, 1.0);
        assert_eq!((span.start, span.end), (0, 3));
        assert!((span.fraction - 0.5).abs() < 1e-9);
    }

    #[test]
    fn lyric_clock_interpolates_between_samples() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut c = LyricClock::default();
        assert_eq!(c.tick(10.0, true, t0), 10.0);
        let mid = c.tick(10.0, true, ms(50));
        assert!((mid - 10.05).abs() < 1e-6, "{mid}");
        // A slightly-late sample never pulls the clock backwards.
        let next = c.tick(10.08, true, ms(100));
        assert!(next >= mid && next <= 10.1 + 1e-6, "{next}");
        // A seek snaps.
        assert_eq!(c.tick(42.0, true, ms(116)), 42.0);
        assert_eq!(c.tick(3.0, true, ms(132)), 3.0);
        // Paused reports the raw position.
        assert_eq!(c.tick(3.5, false, ms(500)), 3.5);
    }

    #[test]
    fn click_through_style_toggles_transparent_bit() {
        let base: isize = 0x100;
        let locked = click_through_ex_style(base, true);
        assert_eq!(locked & WS_EX_TRANSPARENT_BITS, WS_EX_TRANSPARENT_BITS);
        assert_eq!(locked & WS_EX_LAYERED_BITS, WS_EX_LAYERED_BITS);
        assert_eq!(locked & base, base);
        let unlocked = click_through_ex_style(locked, false);
        assert_eq!(unlocked & WS_EX_TRANSPARENT_BITS, 0);
        assert_eq!(unlocked & base, base);
    }

    #[test]
    fn window_height_grows_with_layout() {
        assert_eq!(
            window_height_for(18, false, false),
            DESKTOP_LYRICS_MIN_HEIGHT
        );
        assert!(window_height_for(36, true, true) > window_height_for(36, false, false));
    }
}
