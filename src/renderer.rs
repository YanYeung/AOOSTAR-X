use crate::agent_state::{AgentDisplayState, AgentRenderSummary};
use crate::config::{
    BOLD_FONTS, FRAME_BYTES, REGULAR_FONTS, SCREEN_HEIGHT, SCREEN_WIDTH,
};
use crate::protocol::{build_test_pattern_rgb, rgb888_to_rgb565_le};
use crate::quota::{AgentQuota, QuotaBucket, QuotaSnapshot};
use crate::sys_metrics::SysMetricsSnapshot;
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use std::ffi::c_void;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileSizeEx, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    PAGE_READONLY,
};

struct MmapFont {
    file_handle: HANDLE,
    mapping_handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

unsafe impl Send for MmapFont {}
unsafe impl Sync for MmapFont {}

impl MmapFont {
    fn open(path: &str) -> Option<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let file_handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0x80000000, // GENERIC_READ
                FILE_SHARE_READ,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if file_handle == INVALID_HANDLE_VALUE || file_handle.is_null() {
            return None;
        }
        let mut size_i64: i64 = 0;
        if unsafe { GetFileSizeEx(file_handle, &mut size_i64) } == 0 || size_i64 <= 0 {
            unsafe { CloseHandle(file_handle) };
            return None;
        }
        let len = size_i64 as usize;

        let mapping_handle = unsafe {
            CreateFileMappingW(
                file_handle,
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping_handle.is_null() {
            unsafe { CloseHandle(file_handle) };
            return None;
        }

        let view = unsafe { MapViewOfFile(mapping_handle, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            unsafe {
                CloseHandle(mapping_handle);
                CloseHandle(file_handle);
            }
            return None;
        }

        // Validate ab_glyph parses index 0 cleanly
        let slice = unsafe { std::slice::from_raw_parts(view.Value as *const u8, len) };
        if FontRef::try_from_slice_and_index(slice, 0).is_err() {
            unsafe {
                UnmapViewOfFile(view);
                CloseHandle(mapping_handle);
                CloseHandle(file_handle);
            }
            return None;
        }

        Some(Self {
            file_handle,
            mapping_handle,
            view,
            len,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view.Value as *const u8, self.len) }
    }

    fn font_ref(&self) -> Option<FontRef<'_>> {
        FontRef::try_from_slice_and_index(self.as_slice(), 0).ok()
    }
}

impl Drop for MmapFont {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                UnmapViewOfFile(self.view);
                self.view = MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: std::ptr::null_mut::<c_void>(),
                };
            }
            if !self.mapping_handle.is_null() {
                CloseHandle(self.mapping_handle);
            }
            if !self.file_handle.is_null() && self.file_handle != INVALID_HANDLE_VALUE {
                CloseHandle(self.file_handle);
            }
        }
    }
}

pub struct FontBank {
    regular: Option<MmapFont>,
    bold: Option<MmapFont>,
}

impl FontBank {
    pub fn load_system() -> Self {
        Self::from_paths(REGULAR_FONTS, BOLD_FONTS)
    }

    pub fn from_paths(regular_paths: &[&str], bold_paths: &[&str]) -> Self {
        let regular = regular_paths.iter().find_map(|p| MmapFont::open(p));
        let bold = bold_paths.iter().find_map(|p| MmapFont::open(p));
        Self { regular, bold }
    }

    #[cfg(test)]
    pub fn has_system_fonts(&self) -> bool {
        self.regular.is_some() || self.bold.is_some()
    }

    fn regular_font(&self) -> Option<FontRef<'_>> {
        self.regular
            .as_ref()
            .and_then(|m| m.font_ref())
            .or_else(|| self.bold.as_ref().and_then(|m| m.font_ref()))
    }

    fn bold_font(&self) -> Option<FontRef<'_>> {
        self.bold
            .as_ref()
            .and_then(|m| m.font_ref())
            .or_else(|| self.regular.as_ref().and_then(|m| m.font_ref()))
    }
}

#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    pub sys: SysMetricsSnapshot,
    pub codex: AgentRenderSummary,
    pub antigravity: AgentRenderSummary,
    pub quota: QuotaSnapshot,
    pub serial_connected: bool,
}

#[derive(Debug, Clone, Copy)]
struct Rgb(u8, u8, u8);

impl Rgb {
    fn to_color(self, alpha: u8) -> Color {
        Color::from_rgba8(self.0, self.1, self.2, alpha)
    }
}

const BG_MAIN: Rgb = Rgb(13, 17, 23); // #0D1117
const BG_CARD: Rgb = Rgb(22, 27, 34); // #161B22
const BORDER_CARD: Rgb = Rgb(48, 54, 61); // #30363D
const TRACK_BG: Rgb = Rgb(33, 38, 45); // #21262D
const TEXT_PRIMARY: Rgb = Rgb(240, 246, 252); // #F0F6FC
const TEXT_FOOTER: Rgb = Rgb(175, 184, 193); // #AFB8C1

const ACCENT_BLUE: Rgb = Rgb(56, 139, 253);
const ACCENT_GREEN: Rgb = Rgb(63, 185, 80);
const ACCENT_AMBER: Rgb = Rgb(210, 153, 34);
const ACCENT_RED: Rgb = Rgb(248, 81, 73);
const ACCENT_CYAN: Rgb = Rgb(57, 197, 207);
const ACCENT_PURPLE: Rgb = Rgb(163, 113, 247);
const ACCENT_GRAY: Rgb = Rgb(110, 118, 129);

fn metric_bar_color(pct: f32) -> Rgb {
    if pct >= 85.0 {
        ACCENT_RED
    } else if pct >= 60.0 {
        ACCENT_AMBER
    } else {
        ACCENT_BLUE
    }
}

fn quota_remaining_color(remaining_pct: f32) -> Rgb {
    if remaining_pct < 20.0 {
        ACCENT_RED
    } else if remaining_pct < 50.0 {
        ACCENT_AMBER
    } else {
        ACCENT_GREEN
    }
}

fn state_visuals(st: AgentDisplayState) -> (&'static str, Rgb) {
    match st {
        AgentDisplayState::ApprovalRequested => ("审批请求", ACCENT_AMBER),
        AgentDisplayState::RunningTool => ("执行工具", ACCENT_GREEN),
        AgentDisplayState::Thinking => ("推理中", ACCENT_BLUE),
        AgentDisplayState::StepDone => ("步骤完成", ACCENT_CYAN),
        AgentDisplayState::BackgroundBusy => ("后台运行", ACCENT_PURPLE),
        AgentDisplayState::Interrupted => ("已中断", ACCENT_AMBER),
        AgentDisplayState::Error => ("执行异常", ACCENT_RED),
        AgentDisplayState::SyncDegraded => ("SYNC DEGRADED", ACCENT_RED),
        AgentDisplayState::Stale => ("超时失活", ACCENT_GRAY),
        AgentDisplayState::Idle => ("空闲", ACCENT_GREEN),
        AgentDisplayState::Unknown => ("未连接", ACCENT_GRAY),
    }
}

fn draw_rounded_rect_fill(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_rounded_rect_stroke(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    width: f32,
) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_card(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32) {
    draw_rounded_rect_fill(pixmap, x, y, w, h, 10.0, BG_CARD.to_color(255));
    draw_rounded_rect_stroke(pixmap, x, y, w, h, 10.0, BORDER_CARD.to_color(255), 1.2);
}

fn draw_progress_bar(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, pct: f32, fg: Rgb) {
    draw_rounded_rect_fill(pixmap, x, y, w, h, h * 0.5, TRACK_BG.to_color(255));
    let frac = (pct / 100.0).clamp(0.0, 1.0);
    let fw = (w * frac).max(if frac > 0.0 { h } else { 0.0 });
    if fw > 0.5 {
        draw_rounded_rect_fill(pixmap, x, y, fw, h, h * 0.5, fg.to_color(255));
    }
}

fn draw_cpu_sparkline(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, history: &[f32]) {
    draw_rounded_rect_fill(pixmap, x, y, w, h, 6.0, Color::from_rgba8(16, 21, 28, 255));
    draw_rounded_rect_stroke(pixmap, x, y, w, h, 6.0, BORDER_CARD.to_color(180), 1.0);

    // Subtle 50% grid line
    let mid_y = y + h * 0.5;
    let mut grid_pb = PathBuilder::new();
    grid_pb.move_to(x + 4.0, mid_y);
    grid_pb.line_to(x + w - 4.0, mid_y);
    if let Some(gp) = grid_pb.finish() {
        let mut gp_paint = Paint::default();
        gp_paint.set_color(Color::from_rgba8(48, 54, 61, 140));
        let st = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&gp, &gp_paint, &st, Transform::identity(), None);
    }

    if history.is_empty() {
        return;
    }

    let pad_x = 4.0;
    let pad_y = 4.0;
    let plot_w = w - pad_x * 2.0;
    let plot_h = h - pad_y * 2.0;
    let count = history.len();

    let pt = |idx: usize, val: f32| -> (f32, f32) {
        let px = if count <= 1 {
            x + pad_x + plot_w
        } else {
            let offset_slots = 60usize.saturating_sub(count);
            let slot = offset_slots + idx;
            x + pad_x + (slot as f32 / 59.0) * plot_w
        };
        let py = y + pad_y + plot_h * (1.0 - (val.clamp(0.0, 100.0) / 100.0));
        (px, py)
    };

    let mut line_pb = PathBuilder::new();
    let mut area_pb = PathBuilder::new();
    let (x0, y0) = pt(0, history[0]);
    line_pb.move_to(x0, y0);
    area_pb.move_to(x0, y + h - pad_y);
    area_pb.line_to(x0, y0);

    let mut last_x = x0;
    for (i, &val) in history.iter().enumerate().skip(1) {
        let (px, py) = pt(i, val);
        line_pb.line_to(px, py);
        area_pb.line_to(px, py);
        last_x = px;
    }
    area_pb.line_to(last_x, y + h - pad_y);
    area_pb.close();

    if let Some(area_path) = area_pb.finish() {
        let mut ap = Paint::default();
        ap.set_color(Color::from_rgba8(56, 139, 253, 55));
        ap.anti_alias = true;
        pixmap.fill_path(&area_path, &ap, FillRule::Winding, Transform::identity(), None);
    }

    if let Some(line_path) = line_pb.finish() {
        let mut lp = Paint::default();
        lp.set_color(ACCENT_BLUE.to_color(255));
        lp.anti_alias = true;
        let stroke = Stroke {
            width: 2.5,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&line_path, &lp, &stroke, Transform::identity(), None);
    }
}

#[inline]
fn blend_opaque_pixel(pixmap: &mut Pixmap, x: i32, y: i32, fg: Rgb, cov: f32) {
    if x < 0 || y < 0 || x >= SCREEN_WIDTH as i32 || y >= SCREEN_HEIGHT as i32 {
        return;
    }
    let a = cov.clamp(0.0, 1.0);
    if a <= 0.004 {
        return;
    }
    let idx = ((y as usize) * SCREEN_WIDTH + (x as usize)) * 4;
    let data = pixmap.data_mut();
    let inv = 1.0 - a;
    data[idx] = ((fg.0 as f32 * a) + (data[idx] as f32 * inv)).round() as u8;
    data[idx + 1] = ((fg.1 as f32 * a) + (data[idx + 1] as f32 * inv)).round() as u8;
    data[idx + 2] = ((fg.2 as f32 * a) + (data[idx + 2] as f32 * inv)).round() as u8;
    data[idx + 3] = 255;
}

/// Minimal 5x7 ASCII bitmap fallback when all system font files are absent.
fn ascii_5x7_glyph(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x10, 0x1E, 0x01, 0x01, 0x1E],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '%' => [0x19, 0x1A, 0x02, 0x04, 0x08, 0x0B, 0x13],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        'A' | 'a' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' | 'b' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' | 'c' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' | 'd' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' | 'e' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' | 'f' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' | 'g' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' | 'h' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' | 'i' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' | 'j' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' | 'k' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' | 'l' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' | 'm' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' | 'n' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' | 'o' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' | 'p' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' | 'q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' | 'r' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' | 's' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' | 't' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' | 'u' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' | 'v' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' | 'w' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' | 'x' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' | 'y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' | 'z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}

fn draw_ascii_fallback(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    y_top: f32,
    px_size: f32,
    color: Rgb,
    max_width: f32,
) {
    let scale = (px_size / 8.0).max(1.0).round() as i32;
    let adv = 6 * scale;
    let mut cx = x.round() as i32;
    let cy = y_top.round() as i32;
    let max_x = (x + max_width).round() as i32;

    for ch in text.chars() {
        if cx + 5 * scale > max_x {
            break;
        }
        let rows = ascii_5x7_glyph(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            blend_opaque_pixel(
                                pixmap,
                                cx + rx * scale + sx,
                                cy + (ry as i32) * scale + sy,
                                color,
                                1.0,
                            );
                        }
                    }
                }
            }
        }
        cx += adv;
    }
}

fn measure_text_width(font: Option<&FontRef<'_>>, text: &str, px_size: f32) -> f32 {
    let Some(f) = font else {
        let scale = (px_size / 8.0).max(1.0).round();
        return (text.chars().count() as f32) * 6.0 * scale;
    };
    let sf = f.as_scaled(PxScale::from(px_size));
    let mut w = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = f.glyph_id(ch);
        if let Some(p) = prev {
            w += sf.kern(p, gid);
        }
        w += sf.h_advance(gid);
        prev = Some(gid);
    }
    w
}

fn truncate_to_width(font: Option<&FontRef<'_>>, text: &str, px_size: f32, max_width: f32) -> String {
    if measure_text_width(font, text, px_size) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        candidate.push_str("...");
        if measure_text_width(font, &candidate, px_size) > max_width {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "...".to_string()
    } else {
        out.push_str("...");
        out
    }
}

fn draw_text(
    pixmap: &mut Pixmap,
    fonts: &FontBank,
    bold: bool,
    text: &str,
    x: f32,
    y_top: f32,
    px_size: f32,
    color: Rgb,
    max_width: f32,
) {
    let font_opt = if bold {
        fonts.bold_font()
    } else {
        fonts.regular_font()
    };
    let Some(font) = font_opt else {
        draw_ascii_fallback(pixmap, text, x, y_top, px_size, color, max_width);
        return;
    };

    let fitted = truncate_to_width(Some(&font), text, px_size, max_width);
    let sf = font.as_scaled(PxScale::from(px_size));
    let baseline_y = y_top + sf.ascent();
    let mut cursor_x = x;
    let mut prev = None;

    for ch in fitted.chars() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            cursor_x += sf.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(PxScale::from(px_size), ab_glyph::point(cursor_x, baseline_y));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                blend_opaque_pixel(pixmap, px, py, color, cov);
            });
        }
        cursor_x += sf.h_advance(gid);
        prev = Some(gid);
    }
}

fn draw_quota_slot(
    pixmap: &mut Pixmap,
    fonts: &FontBank,
    label: &str,
    bucket: Option<QuotaBucket>,
    stale: bool,
    x: f32,
    y: f32,
    w: f32,
) {
    // Inline layout: [5H 28px] [bar h=14] [100% 28px]
    let label_w = 40.0;
    let val_slot_w = 72.0;
    let gap = 6.0;
    let bar_x = x + label_w + gap;
    let bar_w = (w - label_w - val_slot_w - gap * 2.0).max(40.0);
    let bar_y = y + 10.0;

    draw_text(pixmap, fonts, true, label, x, y, 28.0, TEXT_FOOTER, label_w);
    match bucket {
        Some(b) => {
            let pct = b.remaining_pct.clamp(0.0, 100.0);
            let color = quota_remaining_color(pct);
            let val_text = if stale {
                format!("{:.0}%*", pct.round())
            } else {
                format!("{:.0}%", pct.round())
            };
            draw_progress_bar(pixmap, bar_x, bar_y, bar_w, 14.0, pct, color);
            let val_w = measure_text_width(fonts.bold_font().as_ref(), &val_text, 28.0);
            draw_text(
                pixmap,
                fonts,
                true,
                &val_text,
                (x + w - val_w).max(bar_x + bar_w + gap),
                y,
                28.0,
                if stale { TEXT_FOOTER } else { color },
                val_slot_w,
            );
        }
        None => {
            draw_progress_bar(pixmap, bar_x, bar_y, bar_w, 14.0, 0.0, ACCENT_GRAY);
            let val_text = "--";
            let val_w = measure_text_width(fonts.bold_font().as_ref(), val_text, 28.0);
            draw_text(
                pixmap,
                fonts,
                true,
                val_text,
                (x + w - val_w).max(bar_x + bar_w + gap),
                y,
                28.0,
                TEXT_FOOTER,
                val_slot_w,
            );
        }
    }
}

fn draw_agent_card(
    pixmap: &mut Pixmap,
    fonts: &FontBank,
    title: &str,
    is_codex: bool,
    summary: &AgentRenderSummary,
    quota: &AgentQuota,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) {
    draw_card(pixmap, x, y, w, h);

    let (badge_label, accent) = state_visuals(summary.display_state);

    // Left 8px status indicator bar
    draw_rounded_rect_fill(pixmap, x + 2.0, y + 10.0, 8.0, h - 20.0, 4.0, accent.to_color(255));

    // Title
    draw_text(
        pixmap,
        fonts,
        true,
        title,
        x + 22.0,
        y + 8.0,
        38.0,
        TEXT_PRIMARY,
        300.0,
    );

    // Status pill on top right
    let font_bold = fonts.bold_font();
    let pill_text_w = measure_text_width(font_bold.as_ref(), badge_label, 24.0);
    let pill_w = (pill_text_w + 32.0).clamp(110.0, 260.0);
    let pill_x = x + w - 14.0 - pill_w;
    let pill_y = y + 9.0;
    draw_rounded_rect_fill(pixmap, pill_x, pill_y, pill_w, 38.0, 19.0, accent.to_color(48));
    draw_rounded_rect_stroke(pixmap, pill_x, pill_y, pill_w, 38.0, 19.0, accent.to_color(210), 1.5);
    draw_text(
        pixmap,
        fonts,
        true,
        badge_label,
        pill_x + 16.0,
        pill_y + 4.0,
        24.0,
        accent,
        pill_w - 28.0,
    );

    // Primary detail line
    let detail = match summary.display_state {
        AgentDisplayState::SyncDegraded => "SYNC DEGRADED · 等待同会话重置事件".to_string(),
        AgentDisplayState::ApprovalRequested => {
            if is_codex {
                let tn = summary.approval_tool.as_deref().unwrap_or("待确认工具");
                format!("已请求审批: {tn}")
            } else {
                "不可观测审批状态".to_string()
            }
        }
        AgentDisplayState::RunningTool => {
            let tn = summary.primary_tool.as_deref().unwrap_or("tool");
            if summary.active_tool_count > 1 {
                format!("正在运行: {tn} (+{})", summary.active_tool_count - 1)
            } else {
                format!("正在运行: {tn}")
            }
        }
        AgentDisplayState::Thinking => "模型推理中...".to_string(),
        AgentDisplayState::StepDone => "Step done · waiting".to_string(),
        AgentDisplayState::BackgroundBusy => "后台任务运行中 (fullyIdle=false)".to_string(),
        AgentDisplayState::Interrupted => "当前轮次已被用户中断".to_string(),
        AgentDisplayState::Error => "执行异常终止 (ERROR)".to_string(),
        AgentDisplayState::Stale => "超过 180s 无新事件 (已失活)".to_string(),
        AgentDisplayState::Idle => "等待新指令 · 就绪".to_string(),
        AgentDisplayState::Unknown => "等待首个 Hook 事件...".to_string(),
    };

    let detail_color = if matches!(
        summary.display_state,
        AgentDisplayState::Idle | AgentDisplayState::Unknown | AgentDisplayState::Stale
    ) {
        TEXT_FOOTER
    } else {
        TEXT_PRIMARY
    };
    draw_text(
        pixmap,
        fonts,
        true,
        &detail,
        x + 22.0,
        y + 52.0,
        30.0,
        detail_color,
        w - 36.0,
    );

    // 5H / 1W Remaining Quota Bars (inline large typography)
    let quota_x = x + 22.0;
    let quota_y = y + 92.0;
    let quota_total_w = w - 36.0;
    let quota_gap = 26.0;
    let slot_w = (quota_total_w - quota_gap) * 0.5;
    draw_quota_slot(
        pixmap,
        fonts,
        "5H",
        quota.five_hour,
        quota.stale,
        quota_x,
        quota_y,
        slot_w,
    );
    draw_quota_slot(
        pixmap,
        fonts,
        "1W",
        quota.weekly,
        quota.stale,
        quota_x + slot_w + quota_gap,
        quota_y,
        slot_w,
    );

    // Subtle divider line
    let mut div_pb = PathBuilder::new();
    div_pb.move_to(x + 22.0, y + h - 45.0);
    div_pb.line_to(x + w - 14.0, y + h - 45.0);
    if let Some(dp) = div_pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(48, 54, 61, 180));
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&dp, &paint, &stroke, Transform::identity(), None);
    }

    // Footer metadata line
    let proj = summary.project.as_deref().unwrap_or("--");
    let age_str = match summary.secs_since_event {
        Some(s) if s < 60 => format!("{s}s 前"),
        Some(s) => format!("{}m 前", s / 60),
        None => "--".to_string(),
    };
    let footer = format!(
        "项目: {proj}  ·  {}会话  ·  {age_str}",
        summary.active_sessions
    );
    draw_text(
        pixmap,
        fonts,
        false,
        &footer,
        x + 22.0,
        y + h - 37.0,
        24.0,
        TEXT_FOOTER,
        w - 36.0,
    );
}

pub fn render_dashboard(fonts: &FontBank, snap: &RenderSnapshot) -> Pixmap {
    let mut pixmap = Pixmap::new(SCREEN_WIDTH as u32, SCREEN_HEIGHT as u32)
        .expect("960x376 pixmap allocation");
    // Must fill opaque background first so premultiplied RGB stays alpha=255
    pixmap.fill(BG_MAIN.to_color(255));

    // Left Column (316 x 364 at x=6, y=6)
    // 1) Clock & Serial Status Card (6, 6, 316, 100)
    draw_card(&mut pixmap, 6.0, 6.0, 316.0, 100.0);
    draw_text(
        &mut pixmap,
        fonts,
        true,
        &snap.sys.time_hhmmss,
        16.0,
        8.0,
        56.0,
        TEXT_PRIMARY,
        226.0,
    );
    draw_text(
        &mut pixmap,
        fonts,
        false,
        &snap.sys.date_weekday,
        16.0,
        68.0,
        26.0,
        TEXT_FOOTER,
        296.0,
    );
    let ser_color = if snap.serial_connected {
        ACCENT_GREEN
    } else {
        ACCENT_GRAY
    };
    let ser_label = if snap.serial_connected { "在线" } else { "重连" };
    draw_rounded_rect_fill(&mut pixmap, 246.0, 29.0, 12.0, 12.0, 6.0, ser_color.to_color(255));
    draw_text(
        &mut pixmap,
        fonts,
        false,
        ser_label,
        263.0,
        21.0,
        22.0,
        TEXT_FOOTER,
        54.0,
    );

    // 2) CPU Card (6, 112, 316, 138)
    draw_card(&mut pixmap, 6.0, 112.0, 316.0, 138.0);
    draw_text(&mut pixmap, fonts, true, "CPU", 16.0, 118.0, 32.0, TEXT_FOOTER, 110.0);
    let cpu_str = format!("{:.1}%", snap.sys.cpu_percent);
    let cpu_color = metric_bar_color(snap.sys.cpu_percent);
    let cpu_w = measure_text_width(fonts.bold_font().as_ref(), &cpu_str, 42.0);
    draw_text(
        &mut pixmap,
        fonts,
        true,
        &cpu_str,
        (310.0 - cpu_w).max(135.0),
        112.0,
        42.0,
        cpu_color,
        175.0,
    );
    draw_progress_bar(&mut pixmap, 16.0, 162.0, 296.0, 14.0, snap.sys.cpu_percent, cpu_color);
    draw_cpu_sparkline(&mut pixmap, 16.0, 184.0, 296.0, 58.0, &snap.sys.cpu_history);

    // 3) Memory Card (6, 256, 316, 114)
    draw_card(&mut pixmap, 6.0, 256.0, 316.0, 114.0);
    draw_text(&mut pixmap, fonts, true, "内存", 16.0, 262.0, 32.0, TEXT_FOOTER, 110.0);
    let mem_str = format!("{:.1}%", snap.sys.mem_percent);
    let mem_color = metric_bar_color(snap.sys.mem_percent);
    let mem_w = measure_text_width(fonts.bold_font().as_ref(), &mem_str, 42.0);
    draw_text(
        &mut pixmap,
        fonts,
        true,
        &mem_str,
        (310.0 - mem_w).max(135.0),
        256.0,
        42.0,
        mem_color,
        175.0,
    );
    let gb_str = format!(
        "{:.1} / {:.1} GB",
        snap.sys.mem_used_gb, snap.sys.mem_total_gb
    );
    draw_text(&mut pixmap, fonts, true, &gb_str, 16.0, 306.0, 28.0, TEXT_PRIMARY, 296.0);
    draw_progress_bar(&mut pixmap, 16.0, 346.0, 296.0, 14.0, snap.sys.mem_percent, mem_color);

    // Right Column (626 x 364 at x=328, y=6): two 626x179 cards
    draw_agent_card(
        &mut pixmap,
        fonts,
        "Codex",
        true,
        &snap.codex,
        &snap.quota.codex,
        328.0,
        6.0,
        626.0,
        179.0,
    );
    draw_agent_card(
        &mut pixmap,
        fonts,
        "Antigravity",
        false,
        &snap.antigravity,
        &snap.quota.antigravity,
        328.0,
        191.0,
        626.0,
        179.0,
    );

    pixmap
}

pub fn pixmap_to_rgb565_le(pixmap: &Pixmap) -> Vec<u8> {
    let mut out = vec![0u8; FRAME_BYTES];
    let rgba = pixmap.data();
    for (i, px) in rgba.chunks_exact(4).enumerate() {
        let le = rgb888_to_rgb565_le(px[0], px[1], px[2]);
        out[i * 2] = le[0];
        out[i * 2 + 1] = le[1];
    }
    out
}

pub fn save_pixmap_png(pixmap: &Pixmap, path: &Path) -> Result<(), String> {
    let file = File::create(path).map_err(|e| format!("create png {}: {e}", path.display()))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, pixmap.width(), pixmap.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("write png header: {e}"))?;
    writer
        .write_image_data(pixmap.data())
        .map_err(|e| format!("write png data: {e}"))?;
    Ok(())
}

pub fn render_test_pattern_pixmap() -> Pixmap {
    let rgb = build_test_pattern_rgb();
    let mut pixmap = Pixmap::new(SCREEN_WIDTH as u32, SCREEN_HEIGHT as u32).unwrap();
    let dst = pixmap.data_mut();
    for (i, px) in rgb.chunks_exact(3).enumerate() {
        dst[i * 4] = px[0];
        dst[i * 4 + 1] = px[1];
        dst[i * 4 + 2] = px[2];
        dst[i * 4 + 3] = 255;
    }
    pixmap
}

pub fn build_demo_snapshot() -> RenderSnapshot {
    let hist: Vec<f32> = (0..60)
        .map(|i| {
            let base = 24.0 + ((i as f32 * 0.25).sin() * 14.0) + ((i % 9) as f32 * 1.8);
            base.clamp(5.0, 95.0)
        })
        .collect();
    RenderSnapshot {
        sys: SysMetricsSnapshot {
            cpu_percent: 38.4,
            mem_percent: 54.2,
            mem_used_gb: 17.3,
            mem_total_gb: 31.9,
            time_hhmmss: "13:18:42".to_string(),
            date_weekday: "2026-12-08 周二".to_string(),
            cpu_history: hist,
        },
        codex: AgentRenderSummary {
            display_state: AgentDisplayState::ApprovalRequested,
            primary_tool: Some("apply_patch".to_string()),
            active_tool_count: 1,
            approval_tool: Some("Bash".to_string()),
            project: Some("AOOSTAR-X".to_string()),
            active_sessions: 2,
            secs_since_event: Some(3),
        },
        antigravity: AgentRenderSummary {
            display_state: AgentDisplayState::RunningTool,
            primary_tool: Some("run_command".to_string()),
            active_tool_count: 2,
            approval_tool: None,
            project: Some("AOOSTAR-X".to_string()),
            active_sessions: 1,
            secs_since_event: Some(1),
        },
        quota: QuotaSnapshot {
            codex: AgentQuota {
                five_hour: Some(QuotaBucket {
                    remaining_pct: 82.0,
                    reset_unix_secs: None,
                }),
                weekly: Some(QuotaBucket {
                    remaining_pct: 57.0,
                    reset_unix_secs: None,
                }),
                stale: false,
            },
            antigravity: AgentQuota {
                five_hour: Some(QuotaBucket {
                    remaining_pct: 24.0,
                    reset_unix_secs: None,
                }),
                weekly: Some(QuotaBucket {
                    remaining_pct: 44.0,
                    reset_unix_secs: None,
                }),
                stale: false,
            },
        },
        serial_connected: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_system_fonts_mmap_and_chinese_render() {
        let fonts = FontBank::load_system();
        assert!(
            fonts.has_system_fonts(),
            "expected msyh.ttc / msyhbd.ttc to be mapped on Windows"
        );
        let snap = build_demo_snapshot();
        let pixmap = render_dashboard(&fonts, &snap);
        assert_eq!(pixmap.width(), SCREEN_WIDTH as u32);
        assert_eq!(pixmap.height(), SCREEN_HEIGHT as u32);
        // Verify non-background pixels exist and all pixels remain opaque
        let non_bg = pixmap
            .data()
            .chunks_exact(4)
            .filter(|px| px[0] != BG_MAIN.0 || px[1] != BG_MAIN.1 || px[2] != BG_MAIN.2)
            .count();
        assert!(non_bg > 50_000);
        assert!(pixmap.data().chunks_exact(4).all(|px| px[3] == 255));

        let rgb565 = pixmap_to_rgb565_le(&pixmap);
        assert_eq!(rgb565.len(), FRAME_BYTES);
    }

    #[test]
    fn test_fallback_ascii_when_font_paths_missing() {
        let fonts = FontBank::from_paths(&[], &[]);
        assert!(!fonts.has_system_fonts());
        let snap = build_demo_snapshot();
        let pixmap = render_dashboard(&fonts, &snap);
        assert_eq!(pixmap_to_rgb565_le(&pixmap).len(), FRAME_BYTES);
    }
}
