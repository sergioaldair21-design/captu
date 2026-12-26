//! One overlay window, over one monitor: its slice of the frozen screenshot
//! on a display surface, the dimming, crosshair, outlines and labels as
//! projected controls on a canvas above it, and on top an input surface
//! that takes the pointer and keys and draws the magnifier. Selection
//! geometry uses the capture side's desktop grid; each screenshot and
//! magnifier use the monitor's own image pixels.

use super::overlay_api::{self as api, OverlayState};
use super::SurfaceViewport;
#[cfg(any(windows, target_os = "macos"))]
use crate::ui::hud::native;
use jiffshot_capture::{CaptureMapping, Rect};
use jiffshot_doc::text::{self, TextStyle};
use rustolonia::pixel_surface::{Cursor, Interpolation, PixelFormat, Placement, SurfaceInput};
use rustolonia::{
    AppScope, AsControl, Border, Brush, Canvas, Color, FontWeight, Orientation, Panel, PixelSurface, Polyline, Result, StackPanel, TextBlock, Window,
    WindowDecorations,
};

const ACCENT: Color = crate::ui::capture_view::parts::rgb(crate::ui::dark_blue::windows_or(crate::ui::dark_blue::ACCENT_TEXT, 0x2F8CFF));
const CROSSHAIR: Color = Color::rgb(0xE8, 0x45, 0x2C);
const LABEL_BACK: Color = Color::new(238, 20, 21, 25);
const LABEL_BORDER: Color = Color::new(56, 255, 255, 255);
const LABEL_TEXT: Color = Color::rgb(0xF4, 0xF5, 0xF7);
const LABEL_MUTED: Color = Color::rgb(0x9E, 0xA3, 0xAF);
const DIM: Color = Color::new(140, 2, 6, 16);
const FONT: &str = "Segoe UI";
/// Default even grid size used by unit tests.
#[cfg(test)]
const SAMPLES: i32 = 16;
/// Minimum and maximum scroll-wheel zoom offsets around the default (0 = 14×).
pub const MAGNIFIER_ZOOM_MIN: i8 = -4;
pub const MAGNIFIER_ZOOM_MAX: i8 = 3;
/// Magnifier cell zoom factors (4× through 32×; default offset 0 = 14×).
const MAGNIFIER_ZOOMS: [i32; 8] = [4, 5, 7, 10, 14, 18, 24, 32];

/// Returns `(cell_px, display_factor)` for a scroll-wheel `offset`.
pub fn magnifier_zoom_spec(offset: i8, scale: f64) -> (i32, i32) {
    let idx = (offset.clamp(MAGNIFIER_ZOOM_MIN, MAGNIFIER_ZOOM_MAX) - MAGNIFIER_ZOOM_MIN) as usize;
    let factor = MAGNIFIER_ZOOMS[idx];
    let cell = (f64::from(factor) * scale).round().max(3.0) as i32;
    (cell, factor)
}

/// Builds a 1-pixel-thick dotted BGRA8 strip (premultiplied alpha): 2 px dot, 4 px gap.
fn dotted_strip(len: u32) -> Vec<u8> {
    let len = len.max(1) as usize;
    let mut out = vec![0u8; len * 4];
    let alpha = 224u32; // ~88% opacity, crisp without overpowering content
    let b = ((u32::from(CROSSHAIR.b) * alpha + 127) / 255) as u8;
    let g = ((u32::from(CROSSHAIR.g) * alpha + 127) / 255) as u8;
    let r = ((u32::from(CROSSHAIR.r) * alpha + 127) / 255) as u8;
    let dot = [b, g, r, alpha as u8];
    for i in 0..len {
        if (i % 6) < 2 {
            out[i * 4..i * 4 + 4].copy_from_slice(&dot);
        }
    }
    out
}
/// The input surface's background: transparent, but it takes the pointer.
const HIT_TEST_BACKGROUND: u32 = 0x00FF_FFFF;

/// A monitor of the overlay's desktop, in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayMonitor {
    pub rect: Rect,
    pub scale: f64,
    pub pixels: (u32, u32),
    pub mapping: CaptureMapping,
}

/// What every window draws: the session's latest state with its texts and
/// points (desktop pixels).
#[derive(Default)]
pub struct Scene {
    pub state: OverlayState,
    pub title: String,
    pub size: String,
    pub hint: String,
    /// 0.0 shows the hint at a subtle opacity, 1.0 hides it completely.
    pub hint_hidden: f64,
    /// Same scale as `hint_hidden`, for the window label; it starts over
    /// whenever the selection moves to another window or panel.
    pub label_hidden: f64,
    /// Bumped on each restart so an older label fade stops.
    pub label_gen: u64,
    /// Set when the label should start fading afresh; taken by the host.
    pub label_restart: bool,
    /// How long the hint and label stay before fading; `None` keeps them.
    pub fade_hold: Option<std::time::Duration>,
    /// True when the user toggled the dotted crosshair guides off with `G`.
    pub hide_crosshair: bool,
    /// Scroll-wheel zoom offset for the magnifier (`0` = default 14×).
    pub zoom_offset: i8,
    pub help: Vec<String>,
    /// Video guide bounds and their native-pixel dimensions.
    pub guides: Vec<(Rect, (i32, i32))>,
    /// The freehand outline: x, y pairs.
    pub path: Vec<i32>,
    /// Multi-area regions: x, y, w, h.
    pub regions: Vec<i32>,
}

/// A borderless, topmost window over one monitor.
pub struct MonitorWindow {
    pub id: u64,
    /// The monitor, in desktop pixels.
    pub rect: Rect,
    /// The monitor's scale, until the window reports its own.
    scale: f64,
    pixel_size: (u32, u32),
    mapping: CaptureMapping,
    pub(super) viewport: SurfaceViewport,
    pub window: Window,
    snapshot: PixelSurface,
    pub input: PixelSurface,
    decor: Decor,
    /// This monitor's part of the screenshot (BGRA, opaque) and the
    /// magnifier's source, only while a session shows: a whole screen's
    /// pixels per monitor are too much to keep while Jiffshot idles.
    pixels: Vec<u8>,
    /// The scaling the window last reported (to notice a change).
    pub reported_scaling: f64,
    /// Cached magnifier layer side (pixels) so `set_layer` is not called on every move.
    last_mag_side: u32,
    /// Precomputed circular mask & rim blend factors for `last_mag_side`.
    mag_mask: Option<CircleMask>,
    /// Reusable BGRA bitmap buffer for the magnifier (avoids allocating per move).
    mag_buf: Vec<u8>,
}

impl MonitorWindow {
    /// Makes the window (not shown yet); `handler` gets the input surface's
    /// input.
    pub fn new(
        scope: &AppScope,
        id: u64,
        monitor: OverlayMonitor,
        viewport: SurfaceViewport,
        handler: impl FnMut(&SurfaceInput) -> Result<bool> + Send + 'static,
    ) -> Result<Self> {
        let snapshot = scope.create_display_surface()?;
        #[cfg(not(target_os = "macos"))]
        snapshot.set_background(Some(0xFF00_0000))?;
        #[cfg(target_os = "macos")]
        snapshot.set_background(Some(0x0000_0000))?;
        let input = scope.create_pixel_surface(handler)?;
        input.set_background(Some(HIT_TEST_BACKGROUND))?;
        input.set_cursor(Cursor::Cross)?;
        let decor = Decor::new()?;
        let root = {
            let control = Panel::new()?;
            control.children()?.add(snapshot.control())?;
            control.children()?.add(&decor.canvas)?;
            control.children()?.add(input.control())?;
            control
        };
        #[cfg(not(target_os = "macos"))]
        let background = Color::rgb(0, 0, 0);
        #[cfg(target_os = "macos")]
        let background = Color::new(0, 0, 0, 0);
        let window = {
            let control = Window::new()?;
            control.set_title("Jiffshot selection")?;
            control.set_window_decorations(WindowDecorations::None)?;
            control.set_show_activated(false)?;
            control.set_show_in_taskbar(false)?;
            control.set_can_resize(false)?;
            control.set_background(Brush::solid(background))?;
            control.set_content(&root)?;
            control
        };
        #[cfg(target_os = "macos")]
        scope.set_transparent(&window, true)?;
        scope.set_topmost(&window, true)?;
        Ok(MonitorWindow {
            id,
            rect: monitor.rect,
            scale: monitor.scale,
            pixel_size: monitor.pixels,
            mapping: monitor.mapping,
            viewport,
            window,
            snapshot,
            input,
            decor,
            pixels: Vec::new(),
            reported_scaling: 0.0,
            last_mag_side: 0,
            mag_mask: None,
            mag_buf: Vec::new(),
        })
    }

    /// Desktop-coordinate pixels per DIP.
    pub fn scaling(&self) -> f64 {
        // The one window shows the whole desktop screenshot, whatever the compositor scales.
        #[cfg(target_os = "linux")]
        if let Some(width) = self.input.metrics().ok().map(|m| m.width).filter(|w| *w > 0.0) {
            return self.rect.width as f64 / width;
        }
        desktop_scaling(self.scale, self.input.metrics().ok().map(|m| m.scaling))
    }

    pub fn set_monitor(&mut self, monitor: OverlayMonitor, viewport: SurfaceViewport) {
        if self.mapping != monitor.mapping || self.viewport != viewport {
            self.decor.path_shown.clear();
        }
        self.scale = monitor.scale;
        self.pixel_size = monitor.pixels;
        self.mapping = monitor.mapping;
        self.viewport = viewport;
    }

    pub fn monitor(&self) -> OverlayMonitor {
        OverlayMonitor { rect: self.rect, scale: self.scale, pixels: self.pixel_size, mapping: self.mapping }
    }

    /// A point of the window (DIPs) in desktop pixels.
    pub fn desktop(&self, x: f64, y: f64) -> (f64, f64) {
        surface_to_desktop(self.viewport.frame, self.scaling(), x, y)
    }

    /// Takes overlay `session`'s screenshot of this monitor; false when the
    /// session is over.
    pub fn load(&mut self, session: u64) -> std::result::Result<bool, String> {
        let (w, h) = self.pixel_size;
        let stride = w as usize * 4;
        self.pixels.resize(stride * h as usize, 0);
        if !api::copy(session, self.rect, w, h, &mut self.pixels, stride)? {
            return Ok(false);
        }
        make_opaque(&mut self.pixels);
        self.snapshot.set_layer(0, w, h, PixelFormat::Bgra8).map_err(|error| format!("{error:?}"))?;
        self.snapshot.write_layer(0, 0, 0, w, h, &self.pixels, stride).map_err(|error| format!("{error:?}"))?;
        self.snapshot.place_layer(0, self.viewport.placement(), Interpolation::None, 1.0).map_err(|error| format!("{error:?}"))?;
        // Upload the horizontal (layer 0) and vertical (layer 1) dotted crosshair
        // strips once per session so moving the cursor only updates GPU layer rects.
        let h_strip = dotted_strip(w);
        let v_strip = dotted_strip(h);
        self.input.set_layer_pixels(0, w, 1, PixelFormat::Bgra8, &h_strip).map_err(|error| format!("{error:?}"))?;
        self.input.set_layer_pixels(1, 1, h, PixelFormat::Bgra8, &v_strip).map_err(|error| format!("{error:?}"))?;
        self.input.place_layer(0, Placement::Fill, Interpolation::None, 0.0).map_err(|error| format!("{error:?}"))?;
        self.input.place_layer(1, Placement::Fill, Interpolation::None, 0.0).map_err(|error| format!("{error:?}"))?;
        self.last_mag_side = 0;
        Ok(true)
    }

    /// Lets go of the session and frees its screenshot, here and in the
    /// surfaces, so a hidden window holds no pixels between captures.
    pub fn unload(&mut self) -> Result<()> {
        self.pixels = Vec::new();
        self.last_mag_side = 0;
        self.mag_mask = None;
        self.mag_buf.clear();
        self.decor.cache = DecorCache::default();
        self.decor.canvas.set_visible(false)?;
        self.input.set_layer(0, 0, 0, PixelFormat::Bgra8)?;
        self.input.set_layer(1, 0, 0, PixelFormat::Bgra8)?;
        self.input.set_layer(2, 0, 0, PixelFormat::Bgra8)?;
        self.snapshot.set_layer(0, 0, 0, PixelFormat::Bgra8)
    }

    /// Repositions the GPU-composited dotted crosshair guides directly with no
    /// Avalonia layout pass.
    pub fn place_crosshair(&self, cx: i32, cy: i32, visible: bool) -> Result<()> {
        if !visible {
            self.input.place_layer(0, Placement::Fill, Interpolation::None, 0.0)?;
            self.input.place_layer(1, Placement::Fill, Interpolation::None, 0.0)?;
            return Ok(());
        }
        let s = self.scaling();
        let [left, top, right, bottom] = self.mapping.desktop_bounds();
        let [frame_left, frame_top, _, _] = self.viewport.frame;
        let h_rect = Placement::Rect {
            x: (left - frame_left) / s,
            y: (cy as f64 - frame_top) / s,
            width: (right - left) / s,
            height: 1.0 / s,
        };
        let v_rect = Placement::Rect {
            x: (cx as f64 - frame_left) / s,
            y: (top - frame_top) / s,
            width: 1.0 / s,
            height: (bottom - top) / s,
        };
        self.input.place_layer(0, h_rect, Interpolation::None, 1.0)?;
        self.input.place_layer(1, v_rect, Interpolation::None, 1.0)
    }

    /// Draws `scene` over the screenshot.
    pub fn draw(&mut self, scene: &Scene) -> Result<()> {
        let s = self.scaling();
        let [cx, cy] = scene.state.cursor;
        self.place_crosshair(cx, cy, !scene.hide_crosshair)?;
        let magnifier = self.decor.draw(scene, self.mapping, self.viewport.frame, s)?;
        match magnifier {
            Some((at, bitmap)) => {
                let side = at.width as u32;
                if self.last_mag_side != side || self.mag_mask.is_none() {
                    self.input.set_layer(2, side, side, PixelFormat::Bgra8)?;
                    self.last_mag_side = side;
                    self.mag_mask = Some(CircleMask::new(side));
                    self.mag_buf.resize((side * side * 4) as usize, 0);
                }
                // The zoomed pixels come from this monitor's screenshot.
                let mask = self.mag_mask.as_ref().expect("mask initialized");
                bitmap.render_into(&self.pixels, self.mapping, mask, &mut self.mag_buf).map_err(rustolonia::Error::Load)?;
                self.input.write_layer(2, 0, 0, side, side, &self.mag_buf, side as usize * 4)?;
                let d = |v: i32| v as f64 / s;
                let [left, top, _, _] = self.viewport.frame;
                let placement = Placement::Rect {
                    x: (at.x as f64 - left) / s,
                    y: (at.y as f64 - top) / s,
                    width: d(at.width),
                    height: d(at.height),
                };
                self.input.place_layer(2, placement, Interpolation::None, 1.0)
            }
            None => self.input.place_layer(2, Placement::Fill, Interpolation::None, 0.0),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn guide_for_selftest(&self, index: usize) -> Result<Option<super::GuideVisual>> {
        let Some((border, label)) = self.decor.guide_items.get(index) else { return Ok(None) };
        Ok(Some(super::GuideVisual {
            monitor: self.rect,
            scale: self.scaling(),
            bounds: [border.canvas_left()?, border.canvas_top()?, border.width()?, border.height()?],
            label: label.text()?,
            visible: border.is_visible()? && label.is_visible()?,
        }))
    }

    /// Native handle (0 before the window has one).
    #[cfg(any(windows, target_os = "macos"))]
    pub fn hwnd(&self, scope: &AppScope) -> isize {
        native::handle(scope, &self.window)
    }

    /// Lets the window go for good.
    pub fn close(&self) {
        let _ = self.snapshot.detach();
        let _ = self.input.detach();
        let _ = self.window.close();
    }
}

fn surface_to_desktop(frame: [f64; 4], scale: f64, x: f64, y: f64) -> (f64, f64) {
    let [left, top, _, _] = frame;
    (left + x * scale, top + y * scale)
}

fn desktop_scaling(grid: f64, reported: Option<f64>) -> f64 {
    if cfg!(target_os = "macos") {
        grid
    } else {
        reported.filter(|scale| *scale > 0.0).unwrap_or(grid)
    }
}

fn decoration_scaling(grid: f64, monitor_scale: f64) -> f64 {
    if cfg!(target_os = "macos") { grid } else { monitor_scale }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_coordinates_use_the_capture_grid() {
        let expected = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };
        assert_eq!(desktop_scaling(2.0, Some(1.0)), expected);
        assert_eq!(desktop_scaling(2.0, None), 2.0);
    }

    #[test]
    fn decoration_sizes_are_stable_across_mixed_density_monitors() {
        let low_density = decoration_scaling(2.0, 1.0) / 2.0;
        let high_density = decoration_scaling(2.0, 2.0) / 2.0;
        if cfg!(target_os = "macos") {
            assert_eq!((low_density, high_density), (1.0, 1.0));
            assert_eq!(decoration_scaling(2.0, 1.5) / 2.0, 1.0);
        } else {
            assert_eq!((low_density, high_density), (0.5, 1.0));
        }
    }

    #[test]
    fn magnifier_samples_native_pixels_at_mixed_scales_and_negative_origins() {
        let pixels: Vec<u8> = (0..15).flat_map(|index| [index, 70, 80, 255]).collect();
        let side = (SAMPLES * 4 + 2) as u32;
        let mid = side as usize / 2;
        for (rect, cursor) in [
            (Rect::new(-10, -6, 10, 6), (-6, -4)),
            (Rect::new(-3, -2, 5, 3), (-1, -1)),
        ] {
            let mapping = CaptureMapping::new(rect, 5, 3).unwrap();
            let image = Magnifier { cursor: (f64::from(cursor.0), f64::from(cursor.1)), zoom: 4 }.render(&pixels, mapping, side).unwrap();
            let sample = |dx: isize, dy: isize| {
                // Offset by (2, 2) inside each 4x4 cell to stay off the central dotted crosshair.
                let x = (mid as isize + dx * 4 + 2) as usize;
                let y = (mid as isize + dy * 4 + 2) as usize;
                let offset = (y * side as usize + x) * 4;
                &image[offset..offset + 4]
            };
            // Center intersection sits between (-1,-1), (0,-1), (-1,0), and (0,0).
            assert_eq!(sample(0, 0), &[7, 70, 80, 255]);
            assert_eq!(sample(-1, 0), &[6, 70, 80, 255]);
            assert_eq!(sample(1, 0), &[8, 70, 80, 255]);
            assert_eq!(sample(0, -1), &[2, 70, 80, 255]);
            assert_eq!(sample(0, 1), &[12, 70, 80, 255]);
            assert_eq!(sample(-3, 0), &[0, 0, 0, 255]);
            assert_eq!(sample(3, 0), &[0, 0, 0, 255]);
            // Dotted white semi-transparent crosshair blends toward white on dots.
            let dot_at = (mid * side as usize + (mid - 3)) * 4; // x = 30 -> 30 % 5 == 0 (dot)
            assert!(image[dot_at] > 100 && image[dot_at + 1] > 140 && image[dot_at + 2] > 140);
            // Corners outside the circle are fully transparent.
            assert_eq!(&image[0..4], &[0, 0, 0, 0]);
        }
    }

    #[test]
    fn magnifier_uses_fractional_monitor_edges() {
        let pixels: Vec<u8> = (0..15).flat_map(|index| [index, 70, 80, 255]).collect();
        let mapping = CaptureMapping::with_desktop_bounds(
            Rect::new(0, 0, 4, 3), 5, 3, [0.49, -0.49, 4.49, 2.51],
        ).unwrap();
        let side = (SAMPLES * 4 + 2) as u32;
        let mid = side as usize / 2;
        let image = Magnifier { cursor: (1.0, 1.0), zoom: 4 }.render(&pixels, mapping, side).unwrap();
        let sample = |dx: isize, dy: isize| {
            let x = (mid as isize + dx * 4 + 2) as usize;
            let y = (mid as isize + dy * 4 + 2) as usize;
            let offset = (y * side as usize + x) * 4;
            &image[offset..offset + 4]
        };
        assert_eq!(sample(0, 0), &[5, 70, 80, 255]);
        assert_eq!(sample(1, 0), &[6, 70, 80, 255]);
        assert_eq!(sample(-1, 0), &[0, 0, 0, 255]);
        let fractional = Magnifier { cursor: (1.3, 1.0), zoom: 4 }.render(&pixels, mapping, side).unwrap();
        let center = ((mid + 2) * side as usize + (mid + 2)) * 4;
        assert_eq!(&fractional[center..center + 4], &[6, 70, 80, 255]);
        assert!(Magnifier { cursor: (f64::NAN, 1.0), zoom: 4 }.render(&pixels, mapping, side).is_err());
        assert_eq!(surface_to_desktop(mapping.desktop_bounds(), 2.0, 0.25, 0.75), (0.99, 1.01));
        assert_eq!(surface_to_desktop([-2.0, -2.0, 6.0, 4.0], 2.0, 1.25, 1.75), (0.5, 1.5));
    }

    #[test]
    fn magnifier_corner_origin_anchors_and_dodges_cursor() {
        let mon = Rect::new(0, 0, 1920, 1080);
        let (w, h, margin, pad) = (120, 180, 20, 144);
        let br = (1920 - margin - w, 1080 - margin - h);
        let tr = (1920 - margin - w, margin);

        // Cursor in center -> bottom-right corner.
        assert_eq!(magnifier_corner_origin(mon, 960, 540, w, h, margin, pad), br);
        // Cursor well outside the box but inside the 144 px proximity zone -> jumps to top-right.
        assert_eq!(magnifier_corner_origin(mon, br.0 - 120, br.1 - 120, w, h, margin, pad), tr);
        // Cursor near top-right -> jumps back to bottom-right.
        assert_eq!(magnifier_corner_origin(mon, tr.0 - 120, tr.1 + h + 120, w, h, margin, pad), br);

        // Secondary monitor with negative origin alternates bottom-right <-> top-right.
        let left_mon = Rect::new(-1920, -100, 1920, 1080);
        let left_br = (-margin - w, 980 - margin - h);
        let left_tr = (-margin - w, -100 + margin);
        assert_eq!(magnifier_corner_origin(left_mon, -960, 400, w, h, margin, pad), left_br);
        assert_eq!(magnifier_corner_origin(left_mon, left_br.0 - 120, left_br.1 - 120, w, h, margin, pad), left_tr);
    }

    #[test]
    fn magnifier_zoom_levels_stay_even_and_clamped() {
        let mut prev_factor = 0;
        for offset in MAGNIFIER_ZOOM_MIN..=MAGNIFIER_ZOOM_MAX {
            let (cell, factor) = magnifier_zoom_spec(offset, 1.0);
            assert!(cell >= 3);
            assert!(factor > prev_factor);
            prev_factor = factor;
        }
        assert_eq!(magnifier_zoom_spec(-99, 1.0), (4, 4));
        assert_eq!(magnifier_zoom_spec(99, 1.0), (32, 32));
        assert_eq!(magnifier_zoom_spec(0, 1.0), (14, 14));
    }

    #[test]
    fn dotted_strip_alternates_dots_and_gaps() {
        let strip = dotted_strip(12);
        assert_eq!(strip.len(), 12 * 4);
        assert!(strip[3] > 0 && strip[7] > 0);
        assert_eq!(strip[11], 0);
        assert_eq!(strip[23], 0);
        assert!(strip[27] > 0);
    }
}

/// Sets every pixel's alpha (GDI leaves it 0), on all cores: this is
/// between the hotkey and the overlay appearing.
fn make_opaque(pixels: &mut [u8]) {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let chunk = (pixels.len() / 4).div_ceil(threads) * 4;
    if chunk == 0 {
        return;
    }
    std::thread::scope(|scope| {
        for part in pixels.chunks_mut(chunk) {
            scope.spawn(move || part.chunks_exact_mut(4).for_each(|p| p[3] = 255));
        }
    });
}

// ---- text -------------------------------------------------------------------------

fn style(px: f32, bold: bool) -> TextStyle<'static> {
    TextStyle {
        family: FONT,
        size: px,
        bold,
        italic: false,
    }
}

/// The width of `s` at `px` pixels, rounded up (as the text will measure on
/// screen, near enough to place it).
fn text_width(s: &str, px: f32, bold: bool) -> i32 {
    text::layout(s, &style(px, bold), None).width().ceil() as i32
}

/// The height of a line at `px` pixels, rounded up.
fn line_height(px: f32) -> i32 {
    text::layout("Ag", &style(px, false), None).line_height().ceil() as i32
}

// ---- the decorations -------------------------------------------------------------

fn text_block(color: Color, bold: bool) -> Result<TextBlock> {
    {
        let control = TextBlock::new()?;
        control.set_font_family(FONT)?;
        control.set_foreground(Brush::solid(color))?;
        control.set_font_weight(if bold { FontWeight::DemiBold } else { FontWeight::Normal })?;
        Ok(control)
    }
}

fn at(control: &impl AsControl, x: f64, y: f64) -> Result<()> {
    Canvas::set_left(control, x)?;
    Canvas::set_top(control, y)
}

/// Places `b` at `x, y, w, h` (DIPs) and shows it.
fn place(b: &Border, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
    at(b, x, y)?;
    b.set_width(w.max(0.0))?;
    b.set_height(h.max(0.0))?;
    b.set_visible(true)
}

/// An outline `t` thick just outside `r`, in desktop pixels.
fn outline(b: &Border, r: Rect, t: i32, frame: [f64; 4], s: f64) -> Result<()> {
    let [left, top, _, _] = frame;
    let d = |v: i32| v as f64 / s;
    place(b, (r.x as f64 - t as f64 - left) / s, (r.y as f64 - t as f64 - top) / s, d(r.width + 2 * t), d(r.height + 2 * t))?;
    b.set_border_thickness(d(t))
}

fn outline_border(color: Color) -> Result<Border> {
    {
        let control = Border::new()?;
        control.set_border_brush(Brush::solid(color))?;
        control.set_visible(false)?;
        Ok(control)
    }
}

fn filled(color: Color) -> Result<Border> {
    {
        let control = Border::new()?;
        control.set_background(Brush::solid(color))?;
        control.set_visible(false)?;
        Ok(control)
    }
}

/// A modern dark graphite card holding text.
fn panel(child: &dyn AsControl) -> Result<Border> {
    {
        let control = Border::new()?;
        control.set_background(Brush::solid(LABEL_BACK))?;
        control.set_border_brush(Brush::solid(LABEL_BORDER))?;
        control.set_border_thickness(1.0)?;
        control.set_corner_radius(8.0)?;
        control.set_child(child)?;
        control.set_visible(false)?;
        Ok(control)
    }
}

/// Chooses a corner inside `mon` for the magnifier panel:
/// bottom-right by default, alternating to top-right when the pointer enters
/// its padded proximity zone (with left corners only as fallbacks for tiny displays).
fn magnifier_corner_origin(
    mon: Rect,
    cx: i32,
    cy: i32,
    width: i32,
    height: i32,
    margin: i32,
    dodge_pad: i32,
) -> (i32, i32) {
    let min_x = mon.x;
    let max_x = (mon.right() - width).max(min_x);
    let min_y = mon.y;
    let max_y = (mon.bottom() - height).max(min_y);
    let corners = [
        ((mon.right() - margin - width).clamp(min_x, max_x), (mon.bottom() - margin - height).clamp(min_y, max_y)),
        ((mon.right() - margin - width).clamp(min_x, max_x), (mon.y + margin).clamp(min_y, max_y)),
        ((mon.x + margin).clamp(min_x, max_x), (mon.bottom() - margin - height).clamp(min_y, max_y)),
        ((mon.x + margin).clamp(min_x, max_x), (mon.y + margin).clamp(min_y, max_y)),
    ];
    for &(x, y) in &corners {
        if !Rect::new(x, y, width, height).inflate(dodge_pad).contains(cx, cy) {
            return (x, y);
        }
    }
    corners[0]
}

/// Precomputed circular clip spans and anti-aliased rim blend weights for a
/// fixed magnifier diameter, avoiding per-pixel `.sqrt()` on every mouse move.
struct CircleMask {
    side: usize,
    /// Per-row inclusive-exclusive `[start_x, end_x)` inside the outer circle.
    spans: Vec<(usize, usize)>,
    /// `(byte_offset, outer_alpha, rim_mix)` only for pixels along the rim ring.
    rim: Vec<(usize, f32, f32)>,
}

impl CircleMask {
    fn new(side: u32) -> Self {
        let side = side as usize;
        let c = side as f32 * 0.5;
        let r_outer = c - 0.5;
        let r_inner = (r_outer - 2.0).max(0.0);
        let mut spans = Vec::with_capacity(side);
        let mut rim = Vec::new();
        for y in 0..side {
            let dy = y as f32 + 0.5 - c;
            let row = y * side * 4;
            let mut start = side;
            let mut end = 0;
            for x in 0..side {
                let dx = x as f32 + 0.5 - c;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist < r_outer + 0.5 {
                    if start == side {
                        start = x;
                    }
                    end = x + 1;
                    if dist >= r_inner - 0.5 {
                        let outer_a = (r_outer + 0.5 - dist).clamp(0.0, 1.0);
                        let rim_mix = (dist - (r_inner - 0.5)).clamp(0.0, 1.0);
                        rim.push((row + x * 4, outer_a, rim_mix));
                    }
                }
            }
            spans.push((start, end));
        }
        Self { side, spans, rim }
    }
}

/// The magnifier to draw: where (desktop pixels, the accent frame
/// included) and around which pointer position.
struct Magnifier {
    cursor: (f64, f64),
    zoom: i32,
}

impl Magnifier {
    #[cfg(test)]
    fn render(&self, pixels: &[u8], mapping: CaptureMapping, side: u32) -> std::result::Result<Vec<u8>, String> {
        let mask = CircleMask::new(side);
        let mut out = vec![0u8; (side * side * 4) as usize];
        self.render_into(pixels, mapping, &mask, &mut out)?;
        Ok(out)
    }

    /// Renders the circular `mask.side` × `mask.side` BGRA bitmap into `out`
    /// without allocating, centered on the exact intersection of the 4 central
    /// pixels with a subtle semi-transparent dotted white crosshair.
    fn render_into(&self, pixels: &[u8], mapping: CaptureMapping, mask: &CircleMask, out: &mut [u8]) -> std::result::Result<(), String> {
        let side = mask.side as i32;
        let expected = (mask.side * mask.side * 4) as usize;
        if out.len() != expected {
            return Err("magnifier buffer size mismatch".into());
        }
        // Reset background inside the circle to opaque black.
        let black = [0u8, 0u8, 0u8, 255u8];
        for (y, &(start, end)) in mask.spans.iter().enumerate() {
            let row = y * mask.side * 4;
            if start < end {
                for px in out[row + start * 4..row + end * 4].chunks_exact_mut(4) {
                    px.copy_from_slice(&black);
                }
            }
        }
        let mid = side / 2;
        let zoom = self.zoom.max(1);
        let half_cells = (mid + zoom - 1) / zoom;
        let (cx, cy) = mapping.image_point_precise(self.cursor.0, self.cursor.1)
            .ok_or("the magnifier pointer position is invalid")?;
        let (width, height) = mapping.size();
        let stride = width as usize * 4;
        for sy in -half_cells..half_cells {
            let y = cy + sy;
            if y < 0 || y >= height as i32 {
                continue;
            }
            let dy = mid + sy * zoom;
            let row_src = y as usize * stride;
            for sx in -half_cells..half_cells {
                let x = cx + sx;
                if x < 0 || x >= width as i32 {
                    continue;
                }
                let at = row_src + x as usize * 4;
                let Some(color) = pixels.get(at..at + 4) else { continue };
                let color = [color[0], color[1], color[2], 255];
                fill(out, side, Rect::new(mid + sx * zoom, dy, zoom, zoom), color);
            }
        }
        // Semi-transparent dotted white crosshair right on the 4-pixel intersection.
        const ALPHA_NUM: u32 = 148; // ~58% white
        const INV_NUM: u32 = 255 - ALPHA_NUM;
        let blend_white = |px: &mut [u8]| {
            px[0] = ((u32::from(px[0]) * INV_NUM + 255 * ALPHA_NUM + 127) / 255) as u8;
            px[1] = ((u32::from(px[1]) * INV_NUM + 255 * ALPHA_NUM + 127) / 255) as u8;
            px[2] = ((u32::from(px[2]) * INV_NUM + 255 * ALPHA_NUM + 127) / 255) as u8;
            px[3] = 255;
        };
        if (0..side).contains(&mid) {
            let row = (mid as usize) * mask.side * 4;
            for x in 0..mask.side {
                if (x % 5) < 2 {
                    blend_white(&mut out[row + x * 4..row + x * 4 + 4]);
                }
            }
            let col_off = mid as usize * 4;
            for y in 0..mask.side {
                if (y % 5) < 2 {
                    let at = y * mask.side * 4 + col_off;
                    blend_white(&mut out[at..at + 4]);
                }
            }
        }
        // Fast clear outside circular spans and anti-aliased rim blend.
        for (y, &(start, end)) in mask.spans.iter().enumerate() {
            let row = y * mask.side * 4;
            if start >= end {
                out[row..row + mask.side * 4].fill(0);
            } else {
                if start > 0 {
                    out[row..row + start * 4].fill(0);
                }
                if end < mask.side {
                    out[row + end * 4..row + mask.side * 4].fill(0);
                }
            }
        }
        for &(at, outer_a, rim_mix) in &mask.rim {
            let b = out[at] as f32 * (1.0 - rim_mix) + CROSSHAIR.b as f32 * rim_mix;
            let g = out[at + 1] as f32 * (1.0 - rim_mix) + CROSSHAIR.g as f32 * rim_mix;
            let r = out[at + 2] as f32 * (1.0 - rim_mix) + CROSSHAIR.r as f32 * rim_mix;
            out[at] = (b * outer_a).round() as u8;
            out[at + 1] = (g * outer_a).round() as u8;
            out[at + 2] = (r * outer_a).round() as u8;
            out[at + 3] = (255.0 * outer_a).round() as u8;
        }
        Ok(())
    }
}

/// Fills `r` (clipped) of a `side` × `side` BGRA bitmap.
fn fill(out: &mut [u8], side: i32, r: Rect, color: [u8; 4]) {
    let Some(r) = r.intersect(Rect::new(0, 0, side, side)) else { return };
    for y in r.y..r.bottom() {
        let row = (y * side) as usize * 4;
        for px in out[row + r.x as usize * 4..row + r.right() as usize * 4].chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
    }
}

/// A one-pixel ring just outside `r`.
#[allow(dead_code)]
fn ring(out: &mut [u8], side: i32, r: Rect, color: [u8; 4]) {
    fill(out, side, Rect::new(r.x - 1, r.y - 1, r.width + 2, 1), color);
    fill(out, side, Rect::new(r.x - 1, r.bottom(), r.width + 2, 1), color);
    fill(out, side, Rect::new(r.x - 1, r.y, 1, r.height), color);
    fill(out, side, Rect::new(r.right(), r.y, 1, r.height), color);
}

/// Cached layout and text values for `Decor` so pointer moves skip redundant
/// text shaping and Avalonia property writes.
struct DecorCache {
    dim_bounds: (f64, f64, f64, f64),
    dim_empty: Option<bool>,
    dim_thickness: (f64, f64, f64, f64),
    frame_rect: Rect,
    frame_thick: i32,
    px: f32,
    line_h: i32,
    label_title: String,
    label_title_w: i32,
    label_size: String,
    label_size_w: i32,
    label_pos: (i32, i32),
    label_pad: i32,
    label_opacity: f64,
    label_visible: Option<bool>,
    hint_text: String,
    hint_w: i32,
    hint_pos: (i32, i32),
    hint_pad: i32,
    hint_opacity: f64,
    hint_visible: Option<bool>,
    mag_panel: Rect,
    mag_coords_text: String,
    mag_coords_pos: (i32, i32),
    mag_swatch: Rect,
    mag_swatch_rgb: [u8; 3],
    mag_hex_text: String,
    mag_hex_pos: (i32, i32),
    mag_visible: Option<bool>,
    mag_color_visible: Option<bool>,
}

impl Default for DecorCache {
    fn default() -> Self {
        Self {
            dim_bounds: (-1.0, -1.0, -1.0, -1.0),
            dim_empty: None,
            dim_thickness: (-1.0, -1.0, -1.0, -1.0),
            frame_rect: Rect::default(),
            frame_thick: -1,
            px: -1.0,
            line_h: 0,
            label_title: String::new(),
            label_title_w: 0,
            label_size: String::new(),
            label_size_w: 0,
            label_pos: (i32::MIN, i32::MIN),
            label_pad: -1,
            label_opacity: -1.0,
            label_visible: None,
            hint_text: String::new(),
            hint_w: 0,
            hint_pos: (i32::MIN, i32::MIN),
            hint_pad: -1,
            hint_opacity: -1.0,
            hint_visible: None,
            mag_panel: Rect::default(),
            mag_coords_text: String::new(),
            mag_coords_pos: (i32::MIN, i32::MIN),
            mag_swatch: Rect::default(),
            mag_swatch_rgb: [0, 0, 0],
            mag_hex_text: String::new(),
            mag_hex_pos: (i32::MIN, i32::MIN),
            mag_visible: None,
            mag_color_visible: None,
        }
    }
}

/// The controls drawn over the screenshot, on one canvas.
struct Decor {
    canvas: Canvas,
    dim: Border,
    /// Multi-area outlines, made as needed.
    regions: Canvas,
    region_borders: Vec<Border>,
    path: Polyline,
    /// The points the path shows (to rebuild it only when it grew).
    path_shown: Vec<i32>,
    /// Video guides: an outline and its size, made as needed.
    guides: Canvas,
    guide_items: Vec<(Border, TextBlock)>,
    frame: Border,
    label: Border,
    label_title: TextBlock,
    label_size: TextBlock,
    help: Border,
    help_lines: StackPanel,
    help_shown: Vec<String>,
    mag_panel: Border,
    mag_coords: TextBlock,
    mag_swatch: Border,
    mag_hex: TextBlock,
    hint: Border,
    hint_text: TextBlock,
    cache: DecorCache,
}

impl Decor {
    fn new() -> Result<Self> {
        let label_title = text_block(LABEL_MUTED, false)?;
        let label_size = text_block(LABEL_TEXT, true)?;
        let label_row = {
            let control = StackPanel::new()?;
            control.set_orientation(Orientation::Horizontal)?;
            control.children()?.add(&label_title)?;
            control.children()?.add(&label_size)?;
            control
        };
        let help_lines = StackPanel::new()?;
        let hint_text = text_block(LABEL_MUTED, false)?;
        let this = Decor {
            canvas: {
                let control = Canvas::new()?;
                control.set_visible(false)?;
                control
            },
            dim: {
                let control = Border::new()?;
                control.set_border_brush(Brush::solid(DIM))?;
                control
            },
            regions: Canvas::new()?,
            region_borders: Vec::new(),
            path: {
                let control = Polyline::new()?;
                control.set_stroke(Brush::solid(ACCENT))?;
                control.set_visible(false)?;
                control
            },
            path_shown: Vec::new(),
            guides: Canvas::new()?,
            guide_items: Vec::new(),
            frame: outline_border(ACCENT)?,
            label: panel(&label_row)?,
            label_title,
            label_size,
            help: panel(&help_lines)?,
            help_lines,
            help_shown: Vec::new(),
            mag_panel: {
                let control = filled(LABEL_BACK)?;
                control.set_corner_radius(10.0)?;
                control.set_border_brush(Brush::solid(LABEL_BORDER))?;
                control.set_border_thickness(1.0)?;
                control
            },
            mag_coords: { let text = text_block(LABEL_MUTED, false)?; text.set_visible(false)?; text },
            mag_swatch: {
                let control = filled(LABEL_BACK)?;
                control.set_corner_radius(6.0)?;
                control.set_border_brush(Brush::solid(Color::new(90, 255, 255, 255)))?;
                control.set_border_thickness(1.0)?;
                control
            },
            mag_hex: { let text = text_block(LABEL_TEXT, true)?; text.set_visible(false)?; text },
            hint: panel(&hint_text)?,
            hint_text,
            cache: DecorCache::default(),
        };
        let children = this.canvas.children()?;
        children.add(&this.dim)?;
        children.add(&this.regions)?;
        children.add(&this.path)?;
        children.add(&this.guides)?;
        children.add(&this.frame)?;
        children.add(&this.label)?;
        children.add(&this.help)?;
        children.add(&this.mag_panel)?;
        children.add(&this.mag_coords)?;
        children.add(&this.mag_swatch)?;
        children.add(&this.mag_hex)?;
        children.add(&this.hint)?;
        Ok(this)
    }

    /// Draws `scene` over monitor `m` at `s` desktop pixels per DIP;
    /// returns the magnifier to draw, if any.
    fn draw(&mut self, scene: &Scene, mapping: CaptureMapping, frame: [f64; 4], s: f64) -> Result<Option<(Rect, Magnifier)>> {
        let m = mapping.rect();
        let [left, top, right, bottom] = mapping.desktop_bounds();
        let [frame_left, frame_top, _, _] = frame;
        let d = |v: i32| v as f64 / s;
        let dx = |v: i32| (v as f64 - frame_left) / s;
        let dy = |v: i32| (v as f64 - frame_top) / s;
        let content_left = (left - frame_left) / s;
        let content_top = (top - frame_top) / s;
        let st = &scene.state;
        self.canvas.set_visible(true)?;

        // Dimmed, except the lit area: one border around a hole.
        let dim_bounds = (content_left, content_top, (right - left) / s, (bottom - top) / s);
        if self.cache.dim_bounds != dim_bounds {
            place(&self.dim, dim_bounds.0, dim_bounds.1, dim_bounds.2, dim_bounds.3)?;
            self.cache.dim_bounds = dim_bounds;
        }
        let area = st.lit();
        let (lit_left, lit_top, lit_right, lit_bottom) = if st.lit_kind == 2 && area == m {
            (left, top, right, bottom)
        } else {
            (
                (area.x as f64).max(left),
                (area.y as f64).max(top),
                (area.right() as f64).min(right),
                (area.bottom() as f64).min(bottom),
            )
        };
        let dim_empty = area.is_empty() || lit_left >= lit_right || lit_top >= lit_bottom;
        if dim_empty {
            if self.cache.dim_empty != Some(true) {
                self.dim.set_background(Brush::solid(DIM))?;
                self.dim.set_border_thickness(0.0)?;
                self.cache.dim_empty = Some(true);
                self.cache.dim_thickness = (0.0, 0.0, 0.0, 0.0);
            }
        } else {
            if self.cache.dim_empty != Some(false) {
                self.dim.set_background(None::<Brush>)?;
                self.cache.dim_empty = Some(false);
            }
            let thickness = (
                (lit_left - left) / s,
                (lit_top - top) / s,
                (right - lit_right) / s,
                (bottom - lit_bottom) / s,
            );
            if self.cache.dim_thickness != thickness {
                self.dim.set_border_thickness(thickness)?;
                self.cache.dim_thickness = thickness;
            }
        }

        let scale = decoration_scaling(s, st.scale as f64);
        let sc = |v: f64| (v * scale).round() as i32;
        let (cx, cy) = (st.cursor[0], st.cursor[1]);

        let thick = sc(2.0).max(2);
        let regions: Vec<Rect> = scene.regions.chunks_exact(4).map(|r| Rect::new(r[0], r[1], r[2], r[3])).collect();
        while self.region_borders.len() < regions.len() {
            let b = outline_border(ACCENT)?;
            self.regions.children()?.add(&b)?;
            self.region_borders.push(b);
        }
        for (i, b) in self.region_borders.iter().enumerate() {
            match regions.get(i) {
                Some(&r) => outline(b, r, thick, frame, s)?,
                None => b.set_visible(false)?,
            }
        }

        if scene.path.len() >= 4 {
            if self.path_shown != scene.path {
                let points: Vec<String> = scene
                    .path
                    .chunks_exact(2)
                    .map(|p| format!("{:.2},{:.2}", dx(p[0]), dy(p[1])))
                    .collect();
                self.path.set_points(points.join(" "))?;
                self.path.set_stroke_thickness(3.0 / s)?;
                self.path_shown.clone_from(&scene.path);
            }
            self.path.set_visible(true)?;
        } else {
            self.path.set_visible(false)?;
        }

        let font = 13.0 * scale;
        let font_dips = font / s;
        let guides = &scene.guides;
        while self.guide_items.len() < guides.len() {
            let b = outline_border(LABEL_MUTED)?;
            let t = text_block(LABEL_MUTED, false)?;
            self.guides.children()?.add(&b)?;
            self.guides.children()?.add(&t)?;
            self.guide_items.push((b, t));
        }
        for (i, (b, t)) in self.guide_items.iter().enumerate() {
            match guides.get(i) {
                Some(&(g, (gw, gh))) => {
                    outline(b, g, 1, frame, s)?;
                    t.set_text(format!("{gw} × {gh}"))?;
                    t.set_font_size(font_dips)?;
                    at(t, dx(g.x + 6), dy(g.y + 4))?;
                    t.set_visible(true)?;
                }
                None => {
                    b.set_visible(false)?;
                    t.set_visible(false)?;
                }
            }
        }

        // The lit area's frame.
        let area = st.lit();
        if self.cache.frame_rect != area || self.cache.frame_thick != thick {
            outline(&self.frame, area, thick, frame, s)?;
            self.cache.frame_rect = area;
            self.cache.frame_thick = thick;
        }

        // Labels, help, magnifier and hints only on the monitor under the pointer.
        if st.monitor() != m {
            if self.cache.label_visible != Some(false) {
                self.label.set_visible(false)?;
                self.cache.label_visible = Some(false);
            }
            self.help.set_visible(false)?;
            if self.cache.mag_visible != Some(false) {
                self.mag_panel.set_visible(false)?;
                self.mag_coords.set_visible(false)?;
                self.cache.mag_visible = Some(false);
            }
            if self.cache.mag_color_visible != Some(false) {
                self.mag_swatch.set_visible(false)?;
                self.mag_hex.set_visible(false)?;
                self.cache.mag_color_visible = Some(false);
            }
            if self.cache.hint_visible != Some(false) {
                self.hint.set_visible(false)?;
                self.cache.hint_visible = Some(false);
            }
            return Ok(None);
        }
        let mon = m;
        let pad = sc(6.0);
        let px = font as f32;
        let font_changed = (self.cache.px - px).abs() > 0.01;
        if font_changed {
            self.cache.px = px;
            self.cache.line_h = line_height(px);
            self.cache.label_title_w = -1;
            self.cache.label_size_w = -1;
            self.cache.hint_w = -1;
        }
        let line_h = self.cache.line_h;

        if self.cache.label_title != scene.title || self.cache.label_title_w < 0 {
            self.label_title.set_text(&scene.title)?;
            self.label_title.set_visible(!scene.title.is_empty())?;
            self.cache.label_title_w = if scene.title.is_empty() {
                0
            } else {
                text_width(&scene.title, px, false) + sc(10.0)
            };
            self.cache.label_title.clone_from(&scene.title);
        }
        if self.cache.label_size != scene.size || self.cache.label_size_w < 0 {
            self.label_size.set_text(&scene.size)?;
            self.cache.label_size_w = text_width(&scene.size, px, true);
            self.cache.label_size.clone_from(&scene.size);
        }
        let w = self.cache.label_title_w + self.cache.label_size_w + 2 * pad;
        let h = line_h + 2 * pad;
        let mut x = area.x.max(mon.x);
        let mut y = area.y - h - sc(4.0);
        if y < mon.y {
            y = area.y + sc(4.0);
            x += sc(4.0);
        }
        x = x.min(mon.right() - w);
        let label = Rect::new(x, y, w, h);
        if font_changed || self.cache.label_pad != pad {
            self.label_title.set_margin((0.0, 0.0, d(sc(10.0)), 0.0))?;
            self.label_title.set_font_size(font_dips)?;
            self.label_size.set_font_size(font_dips)?;
            self.label.set_padding(d(pad))?;
            self.cache.label_pad = pad;
        }
        if self.cache.label_pos != (label.x, label.y) {
            at(&self.label, dx(label.x), dy(label.y))?;
            self.cache.label_pos = (label.x, label.y);
        }
        let is_manual_drag = st.lit_kind == 0 && !area.is_empty();
        let label_opacity = if is_manual_drag {
            1.0
        } else {
            (0.55 * (1.0 - scene.label_hidden)).clamp(0.0, 0.55)
        };
        if (self.cache.label_opacity - label_opacity).abs() > 0.005 {
            self.label.set_opacity(label_opacity)?;
            self.cache.label_opacity = label_opacity;
        }
        let label_vis = !(area.is_empty() && scene.title.is_empty()) && label_opacity > 0.01;
        if self.cache.label_visible != Some(label_vis) {
            self.label.set_visible(label_vis)?;
            self.cache.label_visible = Some(label_vis);
        }

        if st.has(api::FLAG_HELP) && !scene.help.is_empty() {
            if self.help_shown != scene.help {
                let lines = self.help_lines.children()?;
                lines.clear()?;
                for line in &scene.help {
                    let text = text_block(LABEL_TEXT, false)?;
                    text.set_text(line)?;
                    lines.add(text)?;
                }
                self.help_shown.clone_from(&scene.help);
            }
            let lines = self.help_lines.children()?;
            for i in 0..lines.len()? {
                if let Some(t) = lines.get(i)?.cast::<TextBlock>() {
                    t.set_font_size(font_dips)?;
                    t.set_height(d(line_h))?;
                }
            }
            self.help_lines.set_spacing(d(sc(4.0)))?;
            let w = scene.help.iter().map(|l| text_width(l, px, false)).max().unwrap_or(0) + 2 * pad;
            let h = scene.help.len() as i32 * (line_h + sc(4.0)) + 2 * pad;
            let r = Rect::new(mon.x + (mon.width - w) / 2, mon.y + (mon.height - h) / 2, w, h);
            self.help.set_padding(d(pad))?;
            at(&self.help, dx(r.x), dy(r.y))?;
            self.help.set_visible(true)?;
        } else {
            self.help.set_visible(false)?;
        }

        let mut total = Rect::default();
        let mut magnifier = None;
        if st.has(api::FLAG_MAGNIFIER) {
            #[cfg(target_os = "macos")]
            let magnifier_cursor = (st.cursor_precise[0], st.cursor_precise[1]);
            #[cfg(not(target_os = "macos"))]
            let magnifier_cursor = (f64::from(cx), f64::from(cy));
            let (zoom, factor) = magnifier_zoom_spec(scene.zoom_offset, scale);
            // Fixed even diameter so scrolling zoom never shifts the circle.
            let side = (sc(224.0).max(160) / 2) * 2;
            let mag_gap = sc(8.0);
            let mag_pad_x = sc(12.0);
            let mag_pad_y = sc(8.0);
            let row_gap = sc(5.0);
            let coords_font_dips = (11.5 * scale) / s;
            let hex_font_dips = (13.5 * scale) / s;
            let coords_line_h = line_height((11.5 * scale) as f32);
            let hex_line_h = line_height((13.5 * scale) as f32);
            let panel_h = coords_line_h + hex_line_h + row_gap + 2 * mag_pad_y;
            let margin = sc(20.0);
            let dodge_pad = sc(144.0);
            let (mx, my) = magnifier_corner_origin(mon, cx, cy, side, side + mag_gap + panel_h, margin, dodge_pad);
            total = Rect::new(mx, my, side, side + mag_gap + panel_h);
            magnifier = Some((Rect::new(mx - 1, my - 1, side + 2, side + 2), Magnifier { cursor: magnifier_cursor, zoom }));
            let panel = Rect::new(mx - 1, my + side + mag_gap, side + 2, panel_h);
            if self.cache.mag_panel != panel {
                place(&self.mag_panel, dx(panel.x), dy(panel.y), d(panel.width), d(panel.height))?;
                self.cache.mag_panel = panel;
            }
            let coords_text = format!("{cx}, {cy}  ·  {factor}×");
            if self.cache.mag_coords_text != coords_text {
                self.mag_coords.set_text(&coords_text)?;
                self.cache.mag_coords_text = coords_text;
            }
            if font_changed {
                self.mag_coords.set_font_size(coords_font_dips)?;
            }
            let coords_pos = (panel.x + mag_pad_x, panel.y + mag_pad_y);
            if self.cache.mag_coords_pos != coords_pos {
                at(&self.mag_coords, dx(coords_pos.0), dy(coords_pos.1))?;
                self.cache.mag_coords_pos = coords_pos;
            }
            if self.cache.mag_visible != Some(true) {
                self.mag_coords.set_visible(true)?;
                self.mag_panel.set_visible(true)?;
                self.cache.mag_visible = Some(true);
            }
            if st.has(api::FLAG_COLOR) {
                let rgb = st.color.map(|c| c.clamp(0, 255) as u8);
                let swatch_size = (hex_line_h - 2).max(12);
                let hex_y = panel.y + mag_pad_y + coords_line_h + row_gap;
                let swatch_y = hex_y + (hex_line_h - swatch_size) / 2;
                let swatch = Rect::new(panel.x + mag_pad_x, swatch_y, swatch_size, swatch_size);
                if self.cache.mag_swatch_rgb != rgb || self.cache.mag_color_visible != Some(true) {
                    self.mag_swatch.set_background(Brush::solid(Color::rgb(rgb[0], rgb[1], rgb[2])))?;
                    let hex_text = format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]);
                    if self.cache.mag_hex_text != hex_text {
                        self.mag_hex.set_text(&hex_text)?;
                        self.cache.mag_hex_text = hex_text;
                    }
                    self.cache.mag_swatch_rgb = rgb;
                }
                if self.cache.mag_swatch != swatch {
                    place(&self.mag_swatch, dx(swatch.x), dy(swatch.y), d(swatch.width), d(swatch.height))?;
                    self.cache.mag_swatch = swatch;
                }
                if font_changed {
                    self.mag_hex.set_font_size(hex_font_dips)?;
                }
                let hex_pos = (swatch.right() + sc(8.0), hex_y);
                if self.cache.mag_hex_pos != hex_pos {
                    at(&self.mag_hex, dx(hex_pos.0), dy(hex_pos.1))?;
                    self.cache.mag_hex_pos = hex_pos;
                }
                if self.cache.mag_color_visible != Some(true) {
                    self.mag_swatch.set_visible(true)?;
                    self.mag_hex.set_visible(true)?;
                    self.cache.mag_color_visible = Some(true);
                }
            } else if self.cache.mag_color_visible != Some(false) {
                self.mag_swatch.set_visible(false)?;
                self.mag_hex.set_visible(false)?;
                self.cache.mag_color_visible = Some(false);
            }
        } else {
            if self.cache.mag_visible != Some(false) {
                self.mag_panel.set_visible(false)?;
                self.mag_coords.set_visible(false)?;
                self.cache.mag_visible = Some(false);
            }
            if self.cache.mag_color_visible != Some(false) {
                self.mag_swatch.set_visible(false)?;
                self.mag_hex.set_visible(false)?;
                self.cache.mag_color_visible = Some(false);
            }
        }

        // Key hints at the top of the monitor, at the bottom when they would
        // cover the pointer, the label or the magnifier.
        if self.cache.hint_text != scene.hint || self.cache.hint_w < 0 {
            self.hint_text.set_text(&scene.hint)?;
            self.cache.hint_w = text_width(&scene.hint, px, false);
            self.cache.hint_text.clone_from(&scene.hint);
        }
        let w = self.cache.hint_w + 2 * pad;
        let h = line_h + 2 * pad;
        let top = Rect::new(mon.x + (mon.width - w) / 2, mon.y + sc(12.0), w, h);
        let busy = top.inflate(sc(40.0));
        let covers = busy.contains(cx, cy) || busy.intersect(label).is_some() || (!total.is_empty() && busy.intersect(total).is_some());
        let r = if covers { Rect::new(top.x, mon.bottom() - h - sc(12.0), w, h) } else { top };
        if font_changed || self.cache.hint_pad != pad {
            self.hint_text.set_font_size(font_dips)?;
            self.hint.set_padding(d(pad))?;
            self.cache.hint_pad = pad;
        }
        if self.cache.hint_pos != (r.x, r.y) {
            at(&self.hint, dx(r.x), dy(r.y))?;
            self.cache.hint_pos = (r.x, r.y);
        }
        let hint_opacity = (0.78 * (1.0 - scene.hint_hidden)).clamp(0.0, 0.78);
        if (self.cache.hint_opacity - hint_opacity).abs() > 0.005 {
            self.hint.set_opacity(hint_opacity)?;
            self.cache.hint_opacity = hint_opacity;
        }
        let hint_vis = !scene.hint.is_empty() && hint_opacity > 0.01;
        if self.cache.hint_visible != Some(hint_vis) {
            self.hint.set_visible(hint_vis)?;
            self.cache.hint_visible = Some(hint_vis);
        }
        Ok(magnifier)
    }
}
