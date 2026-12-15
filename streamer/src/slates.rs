use crate::config::{TuckError, Result, config_dir, create_private_dir, verify_safe_regular_file};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use image::{ImageFormat, Rgba, RgbaImage, imageops};
use serde_json::Value;
use std::fs;
use std::io::BufWriter;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const LOGO_BLUE_ACCENT: [u8; 4] = [40, 224, 248, 255];
pub const SLATE_TITLE_WHITE: [u8; 4] = [248, 250, 252, 255];
const BOLD_FONT_PATH: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf";
const LATO_BOLD_FONT_PATH: &str = "/usr/share/fonts/truetype/lato/Lato-Bold.ttf";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocialEntry {
    pub platform: String,
    pub handle: String,
}

#[derive(Debug, Clone)]
pub struct BrandConfig {
    pub title: String,
    pub accent_rgb: [u8; 3],
    pub socials: Vec<SocialEntry>,
    pub source_mtime: i64,
}

impl Default for BrandConfig {
    fn default() -> Self {
        Self {
            title: "TUCKFEED".to_string(),
            accent_rgb: [40, 224, 248],
            socials: Vec::new(),
            source_mtime: 0,
        }
    }
}

pub fn load_brand_config(
    ad_dir: &Path,
    title_override: Option<&str>,
    social_overrides: &[String],
) -> BrandConfig {
    let mut cfg = BrandConfig::default();
    let candidates = [ad_dir.join("brand.json"), config_dir().join("brand.json")];
    for cand in candidates {
        if cand.is_file()
            && !fs::symlink_metadata(&cand).map(|m| m.file_type().is_symlink()).unwrap_or(true)
            && let Ok(text) = fs::read_to_string(&cand)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
        {
            cfg.source_mtime = fs::metadata(&cand).map(|m| m.mtime()).unwrap_or(0);
            if let Some(t) = val.get("title").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                cfg.title = t.to_string();
            }
            if let Some(arr) = val.get("accent_rgb").and_then(|v| v.as_array())
                && arr.len() == 3
                && let (Some(r), Some(g), Some(b)) = (arr[0].as_u64(), arr[1].as_u64(), arr[2].as_u64())
            {
                cfg.accent_rgb = [r.min(255) as u8, g.min(255) as u8, b.min(255) as u8];
            }
            if let Some(socs) = val.get("socials").and_then(|v| v.as_array()) {
                for item in socs.iter().take(2) {
                    if let (Some(p), Some(h)) = (
                        item.get("platform").and_then(|v| v.as_str()),
                        item.get("handle").and_then(|v| v.as_str()),
                    ) && !h.trim().is_empty()
                    {
                        cfg.socials.push(SocialEntry {
                            platform: p.trim().to_ascii_lowercase(),
                            handle: h.trim().to_string(),
                        });
                    }
                }
            }
            break;
        }
    }

    if let Some(t) = title_override.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.title = t.to_string();
    }
    if !social_overrides.is_empty() {
        cfg.socials.clear();
        for raw in social_overrides.iter().take(2) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((plat, handle)) = trimmed.split_once(':') {
                cfg.socials.push(SocialEntry {
                    platform: plat.trim().to_ascii_lowercase(),
                    handle: handle.trim().to_string(),
                });
            } else {
                cfg.socials.push(SocialEntry {
                    platform: "x".to_string(),
                    handle: trimmed.to_string(),
                });
            }
        }
    }
    cfg
}

fn draw_default_emblem(size: u32, accent: [u8; 3]) -> RgbaImage {
    let s = size.max(16);
    let mut img = RgbaImage::new(s, s);
    let c = (s as f32 - 1.0) * 0.5;
    let r = s as f32 * 0.42;
    let stroke = (s as f32 * 0.085).max(2.0);
    let inner = r * 0.46;
    let tri = [
        (c - inner * 0.55, c - inner * 0.78),
        (c + inner * 0.85, c),
        (c - inner * 0.55, c + inner * 0.78),
    ];
    let edge = |ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32| -> f32 {
        (px - ax) * (by - ay) - (py - ay) * (bx - ax)
    };
    for y in 0..s {
        for x in 0..s {
            let px = x as f32;
            let py = y as f32;
            let dist = ((px - c).powi(2) + (py - c).powi(2)).sqrt();
            let ring_cov = (1.0 - ((dist - r).abs() - stroke * 0.5)).clamp(0.0, 1.0);
            let e0 = edge(tri[0].0, tri[0].1, tri[1].0, tri[1].1, px, py);
            let e1 = edge(tri[1].0, tri[1].1, tri[2].0, tri[2].1, px, py);
            let e2 = edge(tri[2].0, tri[2].1, tri[0].0, tri[0].1, px, py);
            let in_tri = (e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0) || (e0 <= 0.0 && e1 <= 0.0 && e2 <= 0.0);
            let cov = if in_tri { 1.0 } else { ring_cov };
            if cov > 0.01 {
                img.put_pixel(x, y, Rgba([accent[0], accent[1], accent[2], (cov * 255.0).round() as u8]));
            }
        }
    }
    img
}

#[derive(Debug, Clone, Copy)]
pub enum SlateKind {
    ComingSoon,
    Intro,
    Outro,
}

impl SlateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ComingSoon => "coming_soon",
            Self::Intro => "intro",
            Self::Outro => "outro",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::ComingSoon => "COMING SOON",
            Self::Intro => "STARTING STREAM",
            Self::Outro => "THANKS FOR WATCHING",
        }
    }
}

pub fn parse_resolution(res: &str) -> Result<(u32, u32)> {
    let (w_s, h_s) = res
        .split_once('x')
        .ok_or_else(|| TuckError::Validation(format!("Invalid resolution format: {res}")))?;
    let w: u32 = w_s
        .parse()
        .map_err(|_| TuckError::Validation(format!("Invalid width in resolution: {res}")))?;
    let h: u32 = h_s
        .parse()
        .map_err(|_| TuckError::Validation(format!("Invalid height in resolution: {res}")))?;
    if w == 0 || h == 0 {
        return Err(TuckError::Validation(format!("Resolution must be positive: {res}")));
    }
    Ok((w, h))
}

pub fn banner_bar_height(height: u32) -> u32 {
    // Fit landscape 19.5:9 (2340x1080) scrcpy cleanly above the bar with 0px top/bottom gap.
    let width_16_9 = (height as f64) * 16.0 / 9.0;
    let raw_game_h = ((width_16_9 * (1080.0 / 2340.0)).round() as u32).max(2);
    let even_game_h = raw_game_h - (raw_game_h % 2);
    let raw_bar = height.saturating_sub(even_game_h).max(60);
    raw_bar + (raw_bar % 2)
}

#[inline]
fn blend_pixel(dst: &mut Rgba<u8>, src: [u8; 4]) {
    let a = src[3] as f32 / 255.0;
    if a <= 0.0 {
        return;
    }
    if a >= 1.0 {
        *dst = Rgba(src);
        return;
    }
    let inv = 1.0 - a;
    dst.0[0] = (src[0] as f32 * a + dst.0[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst.0[1] = (src[1] as f32 * a + dst.0[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst.0[2] = (src[2] as f32 * a + dst.0[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst.0[3] = ((src[3] as f32 + dst.0[3] as f32 * inv).round()).clamp(0.0, 255.0) as u8;
}

fn paste_rgba(canvas: &mut RgbaImage, overlay: &RgbaImage, ox: i32, oy: i32) {
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    for y in 0..overlay.height() as i32 {
        let dy = oy + y;
        if dy < 0 || dy >= ch {
            continue;
        }
        for x in 0..overlay.width() as i32 {
            let dx = ox + x;
            if dx < 0 || dx >= cw {
                continue;
            }
            let src = overlay.get_pixel(x as u32, y as u32).0;
            blend_pixel(canvas.get_pixel_mut(dx as u32, dy as u32), src);
        }
    }
}

fn fill_circle(canvas: &mut RgbaImage, cx: f32, cy: f32, r: f32, color: [u8; 4]) {
    let x0 = (cx - r).floor() as i32;
    let y0 = (cy - r).floor() as i32;
    let x1 = (cx + r).ceil() as i32;
    let y1 = (cy + r).ceil() as i32;
    let r2 = r * r;
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    for y in y0.max(0)..=y1.min(ch - 1) {
        for x in x0.max(0)..=x1.min(cw - 1) {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r2 {
                blend_pixel(canvas.get_pixel_mut(x as u32, y as u32), color);
            }
        }
    }
}

fn sd_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - (bx - r);
    let qy = py.abs() - (by - r);
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

fn draw_ig_icon(size: u32, color: [u8; 4]) -> RgbaImage {
    // True 2D SDF rounded-rectangle outline matching channel banners (4x supersampled).
    let s = size * 4;
    let sf = s as f32;
    let mut im = RgbaImage::new(s, s);
    let pad = sf * 0.08;
    let stroke = (sf * 0.092).max(4.0);
    let half_outer = sf * 0.5 - pad;
    let r_outer = sf * 0.27;
    let half_inner = (half_outer - stroke).max(1.0);
    let r_inner = (r_outer - stroke).max(0.0);
    let c = sf * 0.5;
    let r_in = sf * 0.215;

    for y in 0..s {
        for x in 0..s {
            let px = x as f32 + 0.5 - c;
            let py = y as f32 + 0.5 - c;
            let d_out = sd_round_box(px, py, half_outer, half_outer, r_outer);
            let d_in = sd_round_box(px, py, half_inner, half_inner, r_inner);
            let box_cov = (0.5 - d_out).clamp(0.0, 1.0).min((0.5 + d_in).clamp(0.0, 1.0));

            let ring_d = ((px * px + py * py).sqrt() - r_in).abs() - stroke * 0.5;
            let ring_cov = (0.5 - ring_d).clamp(0.0, 1.0);

            let cov = box_cov.max(ring_cov);
            if cov > 0.01 {
                let a = (color[3] as f32 * cov).round().clamp(0.0, 255.0) as u8;
                im.put_pixel(x, y, Rgba([color[0], color[1], color[2], a]));
            }
        }
    }
    fill_circle(&mut im, sf * 0.72, sf * 0.28, sf * 0.062, color);
    imageops::resize(&im, size, size, imageops::FilterType::Lanczos3)
}

fn point_in_quad(px: f32, py: f32, q: [(f32, f32); 4]) -> bool {
    let mut pos = false;
    let mut neg = false;
    for i in 0..4 {
        let (x0, y0) = q[i];
        let (x1, y1) = q[(i + 1) % 4];
        let cross = (px - x0) * (y1 - y0) - (py - y0) * (x1 - x0);
        if cross > 0.0 {
            pos = true;
        } else if cross < 0.0 {
            neg = true;
        }
        if pos && neg {
            return false;
        }
    }
    true
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
    let proj_x = ax + t * dx;
    let proj_y = ay + t * dy;
    ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt()
}

fn draw_x_icon(size: u32, color: [u8; 4]) -> RgbaImage {
    // Accurate hollow-ribbon + crossing slash X brand mark, 4x supersampled.
    let s = size * 4;
    let sf = s as f32;
    let mut im = RgbaImage::new(s, s);
    let outer = [
        (sf * 0.08, sf * 0.12),
        (sf * 0.34, sf * 0.12),
        (sf * 0.92, sf * 0.88),
        (sf * 0.66, sf * 0.88),
    ];
    let inner = [
        (sf * 0.19, sf * 0.185),
        (sf * 0.295, sf * 0.185),
        (sf * 0.81, sf * 0.815),
        (sf * 0.705, sf * 0.815),
    ];
    let half_w = (sf * 0.0425).max(2.0);
    for y in 0..s {
        for x in 0..s {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let in_ribbon = point_in_quad(px, py, outer) && !point_in_quad(px, py, inner);
            let on_slash = dist_to_segment(px, py, sf * 0.86, sf * 0.12, sf * 0.12, sf * 0.88) <= half_w;
            if in_ribbon || on_slash {
                im.put_pixel(x, y, Rgba(color));
            }
        }
    }
    imageops::resize(&im, size, size, imageops::FilterType::Lanczos3)
}

fn measure_text(font: &FontRef<'_>, text: &str, px_size: f32) -> (f32, f32) {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut width = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            width += scaled.kern(p, gid);
        }
        width += scaled.h_advance(gid);
        prev = Some(gid);
    }
    let height = scaled.ascent() - scaled.descent();
    (width.max(1.0), height.max(1.0))
}

fn measure_tracked_text_ink(font: &FontRef<'_>, text: &str, px_size: f32, tracking: f32) -> (f32, f32, f32, f32) {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let baseline = scaled.ascent();
    let mut caret_x = 0.0f32;
    let mut prev = None;
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    let chars: Vec<char> = text.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        let gid = font.glyph_id(ch);
        if let Some(p) = prev {
            caret_x += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(PxScale::from(px_size), ab_glyph::point(caret_x, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let b = outlined.px_bounds();
            min_x = min_x.min(b.min.x);
            min_y = min_y.min(b.min.y);
            max_x = max_x.max(b.max.x);
            max_y = max_y.max(b.max.y);
        }
        caret_x += scaled.h_advance(gid);
        if idx + 1 < chars.len() {
            caret_x += tracking;
        }
        prev = Some(gid);
    }
    if min_x > max_x {
        let (w, h) = measure_text(font, text, px_size);
        return (0.0, 0.0, w, h);
    }
    (min_x, min_y, (max_x - min_x).max(1.0), (max_y - min_y).max(1.0))
}

struct TrackedStyle {
    px_size: f32,
    tracking: f32,
    color: [u8; 4],
    shadow_offset: i32,
}

fn draw_tracked_text_with_shadow(
    canvas: &mut RgbaImage,
    font: &FontRef<'_>,
    text: &str,
    pos: (f32, f32),
    style: TrackedStyle,
) {
    let (x, y_top) = pos;
    let pass_colors: [([u8; 4], f32); 2] = [([0, 0, 0, 165], style.shadow_offset as f32), (style.color, 0.0)];
    for (col, y_off) in pass_colors {
        if col[3] == 0 {
            continue;
        }
        let scaled = font.as_scaled(PxScale::from(style.px_size));
        let baseline = y_top + y_off + scaled.ascent();
        let mut caret_x = x;
        let mut prev = None;
        let cw = canvas.width() as i32;
        let ch_img = canvas.height() as i32;
        let chars: Vec<char> = text.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                caret_x += scaled.kern(p, gid);
            }
            let glyph = gid.with_scale_and_position(PxScale::from(style.px_size), ab_glyph::point(caret_x, baseline));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    let px = bounds.min.x as i32 + gx as i32;
                    let py = bounds.min.y as i32 + gy as i32;
                    if px >= 0 && px < cw && py >= 0 && py < ch_img && cov > 0.01 {
                        let a = ((col[3] as f32) * cov).round().clamp(0.0, 255.0) as u8;
                        blend_pixel(canvas.get_pixel_mut(px as u32, py as u32), [col[0], col[1], col[2], a]);
                    }
                });
            }
            caret_x += scaled.h_advance(gid);
            if idx + 1 < chars.len() {
                caret_x += style.tracking;
            }
            prev = Some(gid);
        }
    }
}

fn render_bold_tracked_text_layer(
    font: &FontRef<'_>,
    text: &str,
    px_size: f32,
    tracking: f32,
    fill: [u8; 4],
    bold_radius_4x: i32,
) -> RgbaImage {
    let ss = 4.0f32;
    let size4 = px_size * ss;
    let track4 = tracking * ss;
    let (min_x, min_y, ink_w, ink_h) = measure_tracked_text_ink(font, text, size4, track4);
    let pad = (bold_radius_4x * 2 + 16) as f32;
    let cw = (ink_w + pad * 2.0).ceil() as u32;
    let ch = (ink_h + pad * 2.0).ceil() as u32;
    let mut alpha_raw = vec![0u8; (cw * ch) as usize];

    let scaled = font.as_scaled(PxScale::from(size4));
    let start_x = pad - min_x;
    let baseline = pad - min_y + scaled.ascent();
    let mut caret_x = start_x;
    let mut prev = None;
    let chars: Vec<char> = text.chars().collect();
    for (idx, &ch_c) in chars.iter().enumerate() {
        let gid = font.glyph_id(ch_c);
        if let Some(p) = prev {
            caret_x += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(PxScale::from(size4), ab_glyph::point(caret_x, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px >= 0 && px < cw as i32 && py >= 0 && py < ch as i32 && cov > 0.01 {
                    let a = (255.0 * cov).round().clamp(0.0, 255.0) as u8;
                    let idx_buf = (py as u32 * cw + px as u32) as usize;
                    alpha_raw[idx_buf] = alpha_raw[idx_buf].max(a);
                }
            });
        }
        caret_x += scaled.h_advance(gid);
        if idx + 1 < chars.len() {
            caret_x += track4;
        }
        prev = Some(gid);
    }

    let mut alpha_bold = alpha_raw.clone();
    if bold_radius_4x > 0 {
        let r2 = bold_radius_4x * bold_radius_4x;
        let mut offsets = Vec::new();
        for dy in -bold_radius_4x..=bold_radius_4x {
            for dx in -bold_radius_4x..=bold_radius_4x {
                if dx * dx + dy * dy <= r2 && (dx != 0 || dy != 0) {
                    offsets.push((dx, dy));
                }
            }
        }
        for y in 0..ch as i32 {
            for x in 0..cw as i32 {
                let src_a = alpha_raw[(y as u32 * cw + x as u32) as usize];
                if src_a == 0 {
                    continue;
                }
                for &(dx, dy) in &offsets {
                    let nx = x + dx;
                    let ny = y + dy;
                    if nx >= 0 && nx < cw as i32 && ny >= 0 && ny < ch as i32 {
                        let dst_idx = (ny as u32 * cw + nx as u32) as usize;
                        if src_a > alpha_bold[dst_idx] {
                            alpha_bold[dst_idx] = src_a;
                        }
                    }
                }
            }
        }
    }

    let mut rgba4 = RgbaImage::new(cw, ch);
    for (idx_buf, &a) in alpha_bold.iter().enumerate() {
        if a > 0 {
            let x = (idx_buf as u32) % cw;
            let y = (idx_buf as u32) / cw;
            rgba4.put_pixel(x, y, Rgba([fill[0], fill[1], fill[2], a]));
        }
    }
    let target_w = ((cw as f32 / ss).round() as u32).max(1);
    let target_h = ((ch as f32 / ss).round() as u32).max(1);
    let downsampled = imageops::resize(&rgba4, target_w, target_h, imageops::FilterType::Lanczos3);

    let mut min_bx = target_w;
    let mut min_by = target_h;
    let mut max_bx = 0u32;
    let mut max_by = 0u32;
    for y in 0..target_h {
        for x in 0..target_w {
            if downsampled.get_pixel(x, y).0[3] > 6 {
                min_bx = min_bx.min(x);
                min_by = min_by.min(y);
                max_bx = max_bx.max(x);
                max_by = max_by.max(y);
            }
        }
    }
    if min_bx <= max_bx && min_by <= max_by {
        imageops::crop_imm(&downsampled, min_bx, min_by, max_bx - min_bx + 1, max_by - min_by + 1).to_image()
    } else {
        downsampled
    }
}

fn build_ambient_glow(
    size: (u32, u32),
    center: (f32, f32),
    radii: (f32, f32),
    rgb: [u8; 3],
    peak_alpha: u8,
) -> RgbaImage {
    let (w, h) = size;
    let (cx, cy) = center;
    let (rx, ry) = radii;
    let mut glow = RgbaImage::new(w, h);
    let x0 = (cx - rx * 2.2).floor().max(0.0) as u32;
    let x1 = ((cx + rx * 2.2).ceil() as u32).min(w);
    let y0 = (cy - ry * 2.2).floor().max(0.0) as u32;
    let y1 = ((cy + ry * 2.2).ceil() as u32).min(h);
    for y in y0..y1 {
        let dy = (y as f32 - cy) / ry.max(1.0);
        for x in x0..x1 {
            let dx = (x as f32 - cx) / rx.max(1.0);
            let r2 = dx * dx + dy * dy;
            if r2 >= 4.0 {
                continue;
            }
            let val = (-r2).exp();
            let a = (peak_alpha as f32 * val).round() as u8;
            if a > 1 {
                glow.put_pixel(x, y, Rgba([rgb[0], rgb[1], rgb[2], a]));
            }
        }
    }
    glow
}

fn load_font_bytes() -> Result<Vec<u8>> {
    fs::read(BOLD_FONT_PATH)
        .map_err(|e| TuckError::Validation(format!("Missing font {BOLD_FONT_PATH}: {e}")))
}

fn load_body_font_bytes() -> Result<Vec<u8>> {
    if Path::new(LATO_BOLD_FONT_PATH).exists() {
        return fs::read(LATO_BOLD_FONT_PATH)
            .map_err(|e| TuckError::Runtime(format!("Failed reading {LATO_BOLD_FONT_PATH}: {e}")));
    }
    load_font_bytes()
}

fn resolve_display_font_path(ad_dir: &Path) -> Option<PathBuf> {
    for dir in [ad_dir.to_path_buf(), config_dir().join("brand")] {
        for name in ["font.otf", "font.ttf"] {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut fonts: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("otf") || ext.eq_ignore_ascii_case("ttf"))
                })
                .collect();
            fonts.sort();
            if let Some(first) = fonts.into_iter().next() {
                return Some(first);
            }
        }
    }
    None
}

fn load_display_font_bytes(ad_dir: &Path) -> Result<Vec<u8>> {
    if let Some(custom) = resolve_display_font_path(ad_dir) {
        let verified = verify_safe_regular_file(&custom, "display font")?;
        return fs::read(&verified)
            .map_err(|e| TuckError::Runtime(format!("Failed reading {}: {e}", verified.display())));
    }
    load_body_font_bytes()
}

pub fn extract_keyed_emblem(logo_path: &Path) -> Option<RgbaImage> {
    if !logo_path.exists() || fs::symlink_metadata(logo_path).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
        return None;
    }
    let src = image::open(logo_path).ok()?.to_rgba8();
    let mut cropped = if src.width() == 1920 && src.height() == 1080 {
        imageops::crop_imm(&src, 650, 178, 615, 672).to_image()
    } else {
        src
    };
    for p in cropped.pixels_mut() {
        let lum = p.0[0].max(p.0[1]).max(p.0[2]) as f32;
        let alpha = ((lum - 10.0) / 32.0).clamp(0.0, 1.0) * 255.0;
        p.0[3] = alpha.round() as u8;
    }
    Some(cropped)
}

fn ensure_private_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    Ok(())
}

fn write_png_atomic_private(dyn_img: &image::DynamicImage, path: &Path) -> Result<()> {
    ensure_private_parent(path)?;
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(TuckError::Validation(format!(
            "Refusing symlink asset target: {}",
            path.display()
        )));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("asset.png");
    let tmp_path = parent.join(format!(".{fname}.tmp.{}.{nanos}", std::process::id()));
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)
        .map_err(|e| TuckError::Runtime(format!("Failed creating temp PNG {}: {e}", tmp_path.display())))?;
    let mut writer = BufWriter::new(file);
    if let Err(e) = dyn_img.write_to(&mut writer, ImageFormat::Png) {
        let _ = fs::remove_file(&tmp_path);
        return Err(TuckError::Runtime(format!("Failed writing PNG {}: {e}", path.display())));
    }
    drop(writer);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(TuckError::Runtime(format!("Failed saving PNG {}: {e}", path.display())));
    }
    Ok(())
}

fn save_rgb_png(img: &RgbaImage, path: &Path) -> Result<()> {
    let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
    write_png_atomic_private(&image::DynamicImage::ImageRgb8(rgb), path)
}

fn save_rgba_png(img: &RgbaImage, path: &Path) -> Result<()> {
    write_png_atomic_private(&image::DynamicImage::ImageRgba8(img.clone()), path)
}

fn stamp_path_for(asset_path: &Path) -> PathBuf {
    let mut os = asset_path.as_os_str().to_os_string();
    os.push(".stamp");
    PathBuf::from(os)
}

fn file_mtime_sig(path: &Path) -> (i64, i64) {
    fs::symlink_metadata(path)
        .map(|m| (m.mtime(), m.mtime_nsec()))
        .unwrap_or((0, 0))
}

fn read_asset_stamp(asset_path: &Path) -> Option<String> {
    let sp = stamp_path_for(asset_path);
    let safe = verify_safe_regular_file(&sp, "asset stamp").ok()?;
    fs::read_to_string(safe).ok()
}

fn write_asset_stamp(asset_path: &Path, stamp: &str) -> Result<()> {
    use std::io::Write;
    let sp = stamp_path_for(asset_path);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&sp)
        .map_err(|e| TuckError::Runtime(format!("Failed writing stamp {}: {e}", sp.display())))?;
    f.write_all(stamp.as_bytes())
        .map_err(|e| TuckError::Runtime(format!("Failed writing stamp {}: {e}", sp.display())))?;
    Ok(())
}

pub fn ensure_slate_image(
    kind: SlateKind,
    target_path: &Path,
    default_path: &Path,
    resolution: &str,
    ad_dir: &Path,
) -> Result<PathBuf> {
    let (width, height) = parse_resolution(resolution)?;
    let logo_candidate = ad_dir.join("logo.png");
    let (l_s, l_ns) = if logo_candidate.exists() {
        file_mtime_sig(&logo_candidate)
    } else {
        (0, 0)
    };
    let (f_s, f_ns) = resolve_display_font_path(ad_dir)
        .map(|p| file_mtime_sig(&p))
        .unwrap_or((0, 0));
    let expected_stamp = format!("{width}x{height}|{}|{l_s}.{l_ns}|{f_s}.{f_ns}", ad_dir.display());

    if target_path.exists() {
        let resolved = verify_safe_regular_file(target_path, kind.as_str())?;
        if target_path != default_path {
            return Ok(resolved);
        }
        let stamp_matches = read_asset_stamp(&resolved).as_deref() == Some(expected_stamp.as_str());
        if stamp_matches
            && let Ok(im) = image::open(&resolved) {
                let rgb = im.to_rgb8();
                if rgb.width() == width && rgb.height() == height && rgb.get_pixel(0, 0).0 == [0, 0, 0] {
                    return Ok(resolved);
                }
            }
    } else if target_path != default_path {
        return Err(TuckError::Validation(format!(
            "Custom --{} image not found: {}",
            kind.as_str().replace('_', "-"),
            target_path.display()
        )));
    }

    let font_bytes = load_display_font_bytes(ad_dir)?;
    let font = FontRef::try_from_slice(&font_bytes)
        .map_err(|e| TuckError::Runtime(format!("Invalid TrueType font: {e}")))?;

    let scale = height as f32 / 1080.0;
    let mut canvas = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]));

    let emblem = extract_keyed_emblem(&ad_dir.join("logo.png")).map(|em| {
        let eh = (215.0 * scale).round().max(1.0) as u32;
        let ew = ((em.width() as f32 * eh as f32 / em.height().max(1) as f32).round()).max(1.0) as u32;
        imageops::resize(&em, ew, eh, imageops::FilterType::Lanczos3)
    });

    let title = kind.title();
    let mut font_size = (82.0 * scale).max(34.0);
    let mut tracking = 4.2 * scale;
    let (_, _, mut tw, _) = measure_tracked_text_ink(&font, title, font_size, tracking);
    while tw > (width as f32 * 0.82) && font_size > 26.0 {
        font_size -= 4.0;
        tracking = (font_size * 0.05).max(1.5);
        (_, _, tw, _) = measure_tracked_text_ink(&font, title, font_size, tracking);
    }

    let bold_r = (6.0 * scale).round().max(3.0) as i32;
    let title_layer = render_bold_tracked_text_layer(
        &font,
        title,
        font_size,
        tracking,
        SLATE_TITLE_WHITE,
        bold_r,
    );

    let gap = if emblem.is_some() { 42.0 * scale } else { 0.0 };
    let total_h = emblem.as_ref().map(|e| e.height() as f32 + gap).unwrap_or(0.0) + title_layer.height() as f32;
    let top_y = ((height as f32 - total_h) * 0.5).max(0.0);

    if let Some(em) = &emblem {
        let lg = build_ambient_glow(
            (width, height),
            (width as f32 * 0.5, top_y + em.height() as f32 * 0.5),
            (em.width() as f32 * 0.85, em.height() as f32 * 0.60),
            [40, 224, 248],
            38,
        );
        paste_rgba(&mut canvas, &lg, 0, 0);
    }

    let text_y = if let Some(em) = &emblem {
        let ex = ((width as i32 - em.width() as i32) / 2).max(0);
        paste_rgba(&mut canvas, em, ex, top_y.round() as i32);
        top_y + em.height() as f32 + gap
    } else {
        top_y
    };

    let tx = ((width as i32 - title_layer.width() as i32) / 2).max(0);
    let ty = text_y.round() as i32;
    let mut title_shadow = RgbaImage::new(title_layer.width(), title_layer.height());
    for y in 0..title_layer.height() {
        for x in 0..title_layer.width() {
            let a = title_layer.get_pixel(x, y).0[3];
            if a > 0 {
                let sa = ((a as u32 * 185) / 255) as u8;
                title_shadow.put_pixel(x, y, Rgba([0, 0, 0, sa]));
            }
        }
    }
    let shadow_dy = (3.0 * scale).round().max(1.0) as i32;
    paste_rgba(&mut canvas, &title_shadow, tx, ty + shadow_dy);
    paste_rgba(&mut canvas, &title_layer, tx, ty);
    save_rgb_png(&canvas, target_path)?;
    if target_path == default_path {
        write_asset_stamp(target_path, &expected_stamp)?;
    }
    Ok(target_path.to_path_buf())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CamBarSlot {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub fn banner_cam_slot_size(bar_h: u32) -> (u32, u32) {
    let pad_y = ((bar_h as f32 * 0.082).round() as u32).max(8);
    let raw_h = bar_h.saturating_sub(pad_y * 2).max(36);
    let cam_h = raw_h - (raw_h % 2);
    let raw_w = ((cam_h as f64 * 16.0 / 9.0).round() as u32).max(64);
    let cam_w = raw_w - (raw_w % 2);
    (cam_w, cam_h)
}

fn draw_cam_frame_overlay(bar: &RgbaImage, slot: &CamBarSlot, scale: f32, accent: [u8; 3]) -> RgbaImage {
    let mut frame = RgbaImage::new(slot.w, slot.h);
    let hw = slot.w as f32 * 0.5;
    let hh = slot.h as f32 * 0.5;
    let radius = (12.0 * scale).max(6.0);
    let border = (2.0 * scale).max(1.5);
    let border_rgb = [accent[0], accent[1], accent[2]];

    for y in 0..slot.h {
        for x in 0..slot.w {
            let px = x as f32 + 0.5 - hw;
            let py = y as f32 + 0.5 - hh;
            let d = sd_round_box(px, py, hw, hh, radius);
            let bg = bar.get_pixel(slot.x + x, slot.y + y).0;
            let out = if d >= 0.5 {
                [bg[0], bg[1], bg[2], 255]
            } else if d > -0.5 {
                let t = (0.5 - d).clamp(0.0, 1.0);
                [
                    (border_rgb[0] as f32 * t + bg[0] as f32 * (1.0 - t)).round() as u8,
                    (border_rgb[1] as f32 * t + bg[1] as f32 * (1.0 - t)).round() as u8,
                    (border_rgb[2] as f32 * t + bg[2] as f32 * (1.0 - t)).round() as u8,
                    255,
                ]
            } else if d >= -border + 0.5 {
                [border_rgb[0], border_rgb[1], border_rgb[2], 255]
            } else if d > -border - 0.5 {
                let a = ((d + border + 0.5) * 255.0).round().clamp(0.0, 255.0) as u8;
                [border_rgb[0], border_rgb[1], border_rgb[2], a]
            } else {
                [0, 0, 0, 0]
            };
            frame.put_pixel(x, y, Rgba(out));
        }
    }
    frame
}

pub fn ensure_banner_image(
    bot_path: &Path,
    resolution: &str,
    ad_dir: &Path,
    brand: &BrandConfig,
) -> Result<PathBuf> {
    let (path, _) = ensure_banner_assets(bot_path, None, resolution, ad_dir, brand)?;
    Ok(path)
}

pub fn ensure_banner_with_cam(
    bot_path: &Path,
    cam_frame_path: &Path,
    resolution: &str,
    ad_dir: &Path,
    brand: &BrandConfig,
) -> Result<(PathBuf, CamBarSlot)> {
    let (path, slot) = ensure_banner_assets(bot_path, Some(cam_frame_path), resolution, ad_dir, brand)?;
    Ok((
        path,
        slot.ok_or_else(|| TuckError::Runtime("Missing bottom-bar cam slot layout".into()))?,
    ))
}

fn ensure_banner_assets(
    bot_path: &Path,
    cam_frame_path: Option<&Path>,
    resolution: &str,
    ad_dir: &Path,
    brand: &BrandConfig,
) -> Result<(PathBuf, Option<CamBarSlot>)> {
    if !ad_dir.exists() || fs::symlink_metadata(ad_dir).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
        return Err(TuckError::Validation(format!(
            "Invalid banner assets directory: {}",
            ad_dir.display()
        )));
    }
    let logo_candidate = ad_dir.join("logo.png");
    let logo_file = if logo_candidate.exists() {
        Some(verify_safe_regular_file(&logo_candidate, "channel logo")?)
    } else {
        None
    };
    let (width, height) = parse_resolution(resolution)?;
    let bar_h = banner_bar_height(height);
    let (logo_s, logo_ns) = logo_file
        .as_ref()
        .map(|p| file_mtime_sig(p))
        .unwrap_or((0, 0));
    let (font_s, font_ns) = resolve_display_font_path(ad_dir)
        .map(|p| file_mtime_sig(&p))
        .unwrap_or((0, 0));
    let soc_sig: Vec<String> = brand
        .socials
        .iter()
        .map(|s| format!("{}:{}", s.platform, s.handle))
        .collect();
    let expected_stamp = format!(
        "{width}x{bar_h}|{}|{:?}|{}|{logo_s}.{logo_ns}|{font_s}.{font_ns}|{}|{}",
        brand.title,
        brand.accent_rgb,
        soc_sig.join(","),
        brand.source_mtime,
        ad_dir.display(),
    );

    if cam_frame_path.is_none() && bot_path.exists() {
        let r_bot = verify_safe_regular_file(bot_path, "bottom banner")?;
        if read_asset_stamp(&r_bot).as_deref() == Some(expected_stamp.as_str())
            && let Ok(io) = image::open(&r_bot)
        {
            let rgb = io.to_rgb8();
            if rgb.width() == width && rgb.height() == bar_h && rgb.get_pixel(0, 0).0 == [0, 0, 0] {
                return Ok((r_bot, None));
            }
        }
    }

    let display_bytes = load_display_font_bytes(ad_dir)?;
    let body_bytes = load_body_font_bytes()?;
    let display_font = FontRef::try_from_slice(&display_bytes)
        .map_err(|e| TuckError::Runtime(format!("Invalid display font: {e}")))?;
    let body_font = FontRef::try_from_slice(&body_bytes)
        .map_err(|e| TuckError::Runtime(format!("Invalid body font: {e}")))?;

    let emblem = logo_file.as_ref().and_then(|p| extract_keyed_emblem(p));
    let scale = width as f32 / 1280.0;
    let accent = brand.accent_rgb;
    let accent_rgba = [accent[0], accent[1], accent[2], 255];

    // Build pure #000000 black borderless bottom bar matching dark stream slates.
    let mut bar = RgbaImage::from_pixel(width, bar_h, Rgba([0, 0, 0, 255]));

    let eh = (bar_h as f32 * 0.78).round().max(1.0) as u32;
    let logo_img = Some(match emblem {
        Some(em) => {
            let ew = ((em.width() as f32 * eh as f32 / em.height().max(1) as f32).round()).max(1.0) as u32;
            imageops::resize(&em, ew, eh, imageops::FilterType::Lanczos3)
        }
        None => draw_default_emblem(eh, accent),
    });
    let lx = (width as f32 * 0.062).round() as i32;
    let left_inner = lx as f32 + logo_img.as_ref().map(|im| im.width() as f32).unwrap_or(0.0);

    let icon_sz = (22.0 * scale).round().max(14.0) as u32;
    let f_soc = (21.0 * scale).max(13.0);
    let icon_gap = 12.0 * scale;
    let row_gap = 14.0 * scale;
    let soc_tracking = 0.4 * scale;
    let soc_items: Vec<(RgbaImage, &str)> = brand
        .socials
        .iter()
        .take(2)
        .map(|s| {
            let icon = match s.platform.as_str() {
                "ig" | "instagram" => draw_ig_icon(icon_sz, accent_rgba),
                _ => draw_x_icon(icon_sz, accent_rgba),
            };
            (icon, s.handle.as_str())
        })
        .collect();

    let mut row_metrics = Vec::with_capacity(soc_items.len());
    let mut max_row_w = 0.0f32;
    for (_, label) in &soc_items {
        let (_, l_top, lw, lh) = measure_tracked_text_ink(&body_font, label, f_soc, soc_tracking);
        let row_h = (icon_sz as f32).max(lh);
        let row_w = icon_sz as f32 + icon_gap + lw;
        max_row_w = max_row_w.max(row_w);
        row_metrics.push((l_top, lh, row_h));
    }
    let rx_end = width as f32 - (width as f32 * 0.042).round();
    let rx_start = rx_end - max_row_w;

    let bold_r = (5.0 * scale).round().max(2.0) as i32;
    let base_title_px = (62.0 * scale).max(28.0);
    let base_title_tracking = 3.2 * scale;
    let mut title_crop = render_bold_tracked_text_layer(
        &display_font,
        &brand.title,
        base_title_px,
        base_title_tracking,
        [248, 250, 252, 255],
        bold_r,
    );

    let (optical_cx, tx, cam_slot) = if cam_frame_path.is_some() {
        let (cam_w, cam_h) = banner_cam_slot_size(bar_h);
        let right_bound = if soc_items.is_empty() { rx_end } else { rx_start };
        let min_gap = 8.0 * scale;
        let max_title_w = (right_bound - left_inner - cam_w as f32 - 3.0 * min_gap).max(40.0 * scale);
        if title_crop.width() as f32 > max_title_w {
            let ratio = (max_title_w / title_crop.width() as f32).clamp(0.42, 1.0);
            title_crop = render_bold_tracked_text_layer(
                &display_font,
                &brand.title,
                (base_title_px * ratio).max(20.0),
                base_title_tracking * ratio,
                [248, 250, 252, 255],
                bold_r,
            );
        }
        let title_w = title_crop.width() as f32;
        let raw_gap = (right_bound - left_inner - title_w - cam_w as f32) / 3.0;
        let gap = raw_gap.max(min_gap);
        let t_x = (left_inner + gap).round() as i32;
        let max_cx = (right_bound - cam_w as f32 - min_gap).max(0.0);
        let c_x = (t_x as f32 + title_w + gap).round().clamp(0.0, max_cx) as u32;
        let c_y = bar_h.saturating_sub(cam_h) / 2;
        (
            t_x as f32 + title_w * 0.5,
            t_x,
            Some(CamBarSlot {
                x: c_x,
                y: c_y,
                w: cam_w,
                h: cam_h,
            }),
        )
    } else {
        let title_w = title_crop.width() as f32;
        let cx = if soc_items.is_empty() {
            width as f32 * 0.5
        } else {
            (left_inner + rx_start) * 0.5
        };
        (cx, (cx - title_w * 0.5).round() as i32, None)
    };

    if let Some(l_im) = &logo_img {
        let lg = build_ambient_glow(
            (width, bar_h),
            (lx as f32 + l_im.width() as f32 * 0.5, bar_h as f32 * 0.5),
            (l_im.width() as f32 * 0.58, bar_h as f32 * 0.28),
            accent,
            36,
        );
        paste_rgba(&mut bar, &lg, 0, 0);
    }
    let cg = build_ambient_glow(
        (width, bar_h),
        (optical_cx, bar_h as f32 * 0.5),
        (width as f32 * 0.16, bar_h as f32 * 0.28),
        [accent[0] / 2, (accent[1] as u16 * 2 / 3) as u8, (accent[2] as u16 * 4 / 5) as u8],
        24,
    );
    paste_rgba(&mut bar, &cg, 0, 0);
    if let Some(slot) = &cam_slot {
        let cam_glow = build_ambient_glow(
            (width, bar_h),
            (slot.x as f32 + slot.w as f32 * 0.5, bar_h as f32 * 0.5),
            (slot.w as f32 * 0.65, slot.h as f32 * 0.56),
            accent,
            32,
        );
        paste_rgba(&mut bar, &cam_glow, 0, 0);
    }

    if let Some(l_im) = &logo_img {
        let ly = (bar_h as i32 - l_im.height() as i32) / 2;
        paste_rgba(&mut bar, l_im, lx, ly);
    }

    let ty = ((bar_h as f32 - title_crop.height() as f32) * 0.5).round() as i32;
    let mut title_shadow = RgbaImage::new(title_crop.width(), title_crop.height());
    for y in 0..title_crop.height() {
        for x in 0..title_crop.width() {
            let a = title_crop.get_pixel(x, y).0[3];
            if a > 0 {
                let sa = ((a as u32 * 175) / 255) as u8;
                title_shadow.put_pixel(x, y, Rgba([0, 0, 0, sa]));
            }
        }
    }
    let shadow_dy = (2.0 * scale).round().max(1.0) as i32;
    paste_rgba(&mut bar, &title_shadow, tx, ty + shadow_dy);
    paste_rgba(&mut bar, &title_crop, tx, ty);

    if !soc_items.is_empty() {
        let total_soc_h: f32 = row_metrics.iter().map(|m| m.2).sum::<f32>()
            + row_gap * (soc_items.len().saturating_sub(1) as f32);
        let mut ry = (bar_h as f32 - total_soc_h) * 0.5;
        let soc_shadow_dy = (1.0 * scale).round().max(1.0) as i32;
        for (idx, (icon, label)) in soc_items.iter().enumerate() {
            let (l_top, lh, row_h) = row_metrics[idx];
            let iy = (ry + (row_h - icon_sz as f32) * 0.5).round() as i32;
            let mut icon_shadow = RgbaImage::new(icon.width(), icon.height());
            for y in 0..icon.height() {
                for x in 0..icon.width() {
                    let a = icon.get_pixel(x, y).0[3];
                    if a > 0 {
                        let sa = ((a as u32 * 150) / 255) as u8;
                        icon_shadow.put_pixel(x, y, Rgba([0, 0, 0, sa]));
                    }
                }
            }
            paste_rgba(&mut bar, &icon_shadow, rx_start.round() as i32, iy + soc_shadow_dy);
            paste_rgba(&mut bar, icon, rx_start.round() as i32, iy);

            let ty_row = ry + (row_h - lh) * 0.5 - l_top;
            draw_tracked_text_with_shadow(
                &mut bar,
                &body_font,
                label,
                (rx_start + icon_sz as f32 + icon_gap, ty_row),
                TrackedStyle {
                    px_size: f_soc,
                    tracking: soc_tracking,
                    color: [226, 232, 240, 255],
                    shadow_offset: soc_shadow_dy,
                },
            );
            ry += row_h + row_gap;
        }
    }

    if let (Some(frame_path), Some(slot)) = (cam_frame_path, &cam_slot) {
        let frame_img = draw_cam_frame_overlay(&bar, slot, scale, accent);
        save_rgba_png(&frame_img, frame_path)?;
    }
    save_rgb_png(&bar, bot_path)?;
    if cam_frame_path.is_none() {
        write_asset_stamp(bot_path, &expected_stamp)?;
    }
    Ok((bot_path.to_path_buf(), cam_slot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn generates_borderless_black_slates_with_white_title() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_slates_{nanos}"));
        fs::create_dir_all(&td).unwrap();
        let ad = td.join("ad");
        fs::create_dir_all(&ad).unwrap();

        let logo = RgbaImage::from_pixel(120, 120, Rgba([0, 200, 255, 255]));
        logo.save(ad.join("logo.png")).unwrap();

        for kind in [SlateKind::ComingSoon, SlateKind::Intro, SlateKind::Outro] {
            let p = td.join(format!("{}.png", kind.as_str()));
            let out = ensure_slate_image(kind, &p, &p, "1280x720", &ad).unwrap();
            let im = image::open(out).unwrap().to_rgb8();
            assert_eq!((im.width(), im.height()), (1280, 720));
            assert_eq!(im.get_pixel(0, 0).0, [0, 0, 0]);
            assert_eq!(im.get_pixel(21, 360).0, [0, 0, 0]);
            let white_hits = im
                .pixels()
                .filter(|px| px.0[0] > 235 && px.0[1] > 235 && px.0[2] > 235)
                .count();
            assert!(white_hits > 300, "Expected white title pixels, found {white_hits}");
        }
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn generates_even_height_banner_strips() {
        assert_eq!(banner_bar_height(720), 130);
        assert_eq!(banner_bar_height(1080), 194);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_ban_{nanos}"));
        let ad = td.join("ad");
        fs::create_dir_all(&ad).unwrap();
        let brand = BrandConfig::default();
        let bot = td.join("bot.png");
        let rb = ensure_banner_image(&bot, "1280x720", &ad, &brand).unwrap();
        let im = image::open(rb).unwrap().to_rgb8();
        assert_eq!((im.width(), im.height()), (1280, 130));
        assert_eq!(im.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(im.get_pixel(1279, 129).0, [0, 0, 0]);
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn generates_bottom_bar_cam_slot_and_rounded_frame() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_cam_ban_{nanos}"));
        let ad = td.join("ad");
        fs::create_dir_all(&ad).unwrap();
        let brand = BrandConfig {
            title: "AI DRAGO".into(),
            accent_rgb: [40, 224, 248],
            socials: vec![
                SocialEntry {
                    platform: "x".into(),
                    handle: "@krishujeniya".into(),
                },
                SocialEntry {
                    platform: "instagram".into(),
                    handle: "@krishujeniya".into(),
                },
            ],
            source_mtime: 0,
        };
        let bot = td.join("bot_cam.png");
        let frame = td.join("cam_frame.png");
        let (rb, slot) = ensure_banner_with_cam(&bot, &frame, "1920x1080", &ad, &brand).unwrap();
        let bar_im = image::open(rb).unwrap().to_rgb8();
        assert_eq!((bar_im.width(), bar_im.height()), (1920, 194));
        assert_eq!((slot.w, slot.h), (288, 162));
        assert!(slot.x > 800 && slot.x + slot.w < 1650, "unexpected slot.x={}", slot.x);
        assert_eq!(slot.y, 16);

        let frm_im = image::open(frame).unwrap().to_rgba8();
        assert_eq!((frm_im.width(), frm_im.height()), (288, 162));
        assert_eq!(frm_im.get_pixel(144, 81).0[3], 0, "center must be transparent");
        assert_eq!(frm_im.get_pixel(0, 0).0[3], 255, "outer corner must be opaque");
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn banner_stamp_invalidates_on_title_override_or_deleted_logo() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let td = std::env::temp_dir().join(format!("tuckfeed_stamp_inv_{nanos}"));
        let ad = td.join("ad");
        fs::create_dir_all(&ad).unwrap();
        let logo_path = ad.join("logo.png");
        RgbaImage::from_pixel(120, 120, Rgba([0, 220, 255, 255])).save(&logo_path).unwrap();

        let bot = td.join("bot.png");
        let mut brand = BrandConfig {
            title: "FIRST TITLE".into(),
            ..Default::default()
        };
        ensure_banner_image(&bot, "1280x720", &ad, &brand).unwrap();
        let bytes_v1 = fs::read(&bot).unwrap();

        brand.title = "SECOND TITLE".into();
        ensure_banner_image(&bot, "1280x720", &ad, &brand).unwrap();
        let bytes_v2 = fs::read(&bot).unwrap();
        assert_ne!(bytes_v1, bytes_v2, "title override must invalidate banner cache");

        fs::remove_file(&logo_path).unwrap();
        ensure_banner_image(&bot, "1280x720", &ad, &brand).unwrap();
        let bytes_v3 = fs::read(&bot).unwrap();
        assert_ne!(bytes_v2, bytes_v3, "deleted logo.png must invalidate banner cache");

        // Long title with camera slot must still fit left of socials inside bar width.
        let long_brand = BrandConfig {
            title: "ULTRA LONG STREAM CHANNEL NAME".into(),
            socials: vec![SocialEntry {
                platform: "x".into(),
                handle: "@krishujeniya".into(),
            }],
            ..brand
        };
        let cam_bot = td.join("bot_long.png");
        let cam_frm = td.join("frm_long.png");
        let (_, long_slot) = ensure_banner_with_cam(&cam_bot, &cam_frm, "1280x720", &ad, &long_brand).unwrap();
        assert!(long_slot.x + long_slot.w < 1280);

        // Symlink .stamp target must never be read or followed when writing slates.
        let slate_p = td.join("coming_soon.png");
        ensure_slate_image(SlateKind::ComingSoon, &slate_p, &slate_p, "1280x720", &ad).unwrap();
        assert!(ensure_slate_image(SlateKind::ComingSoon, &td.join("missing.png"), &slate_p, "1280x720", &ad).is_err());

        let _ = fs::remove_dir_all(&td);
    }
}
