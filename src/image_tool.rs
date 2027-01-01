use image::imageops::{self, FilterType};
use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::path::Path;
use std::time::Instant;

const PROTOCOL_DEFAULT: &str = "2025-03-26";
const REQUEST_BYTES_MAX: usize = 512 * 1024;
const INLINE_PNG_BYTES_MAX: usize = 4 * 1024 * 1024;
const OUTPUT_DIMENSION_MAX: u32 = 16_384;

#[derive(Debug, Deserialize)]
struct RpcMessage {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResizeFilter {
    #[default]
    Lanczos3,
    Nearest,
    Triangle,
}

impl ResizeFilter {
    fn to_image_filter(self) -> FilterType {
        match self {
            Self::Lanczos3 => FilterType::Lanczos3,
            Self::Nearest => FilterType::Nearest,
            Self::Triangle => FilterType::Triangle,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FitMode {
    #[default]
    Exact,
    Contain,
    Cover,
}

#[derive(Debug, Deserialize)]
struct Point {
    x: u32,
    y: u32,
}

#[derive(Debug, Deserialize)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum ImageArgs {
    Info {
        path: String,
    },
    Crop {
        path: String,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        #[serde(default)]
        normalized: bool,
        #[serde(default = "default_scale")]
        scale: f64,
        #[serde(default)]
        filter: ResizeFilter,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        inline: Option<bool>,
    },
    Resize {
        path: String,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        fit: FitMode,
        #[serde(default)]
        filter: ResizeFilter,
        output: String,
        #[serde(default)]
        inline: bool,
    },
    Diff {
        path_a: String,
        path_b: String,
        #[serde(default = "default_amplify")]
        amplify: u8,
        #[serde(default)]
        threshold: u8,
        #[serde(default)]
        side_by_side: bool,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        inline: bool,
    },
    Grid {
        paths: Vec<String>,
        #[serde(default)]
        columns: Option<u32>,
        #[serde(default = "default_padding")]
        padding: u32,
        #[serde(default = "default_bg_hex")]
        background: String,
        #[serde(default)]
        cell_width: Option<u32>,
        #[serde(default)]
        cell_height: Option<u32>,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        inline: Option<bool>,
    },
    RemoveBg {
        path: String,
        #[serde(default = "default_tolerance")]
        tolerance: u8,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        trim: bool,
        #[serde(default)]
        pad: u32,
        #[serde(default)]
        size: Option<u32>,
        output: String,
        #[serde(default)]
        inline: bool,
    },
    Sample {
        path: String,
        #[serde(default)]
        points: Vec<Point>,
        #[serde(default)]
        region: Option<Region>,
    },
}

fn default_scale() -> f64 {
    1.0
}

fn default_amplify() -> u8 {
    4
}

fn default_padding() -> u32 {
    4
}

fn default_bg_hex() -> String {
    "#181818".to_owned()
}

fn default_tolerance() -> u8 {
    24
}

struct ToolOutput {
    metadata: Value,
    inline_png: Option<Vec<u8>>,
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn rgba_hex(pixel: Rgba<u8>) -> String {
    format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        pixel[0], pixel[1], pixel[2], pixel[3]
    )
}

fn parse_hex_color(raw: &str) -> Result<Rgba<u8>, String> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    let parse_byte = |slice: &str| {
        u8::from_str_radix(slice, 16).map_err(|_| format!("Invalid hex color: {raw}"))
    };
    match hex.len() {
        6 => Ok(Rgba([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            255,
        ])),
        8 => Ok(Rgba([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            parse_byte(&hex[6..8])?,
        ])),
        _ => Err(format!("Expected #RRGGBB or #RRGGBBAA color, got: {raw}")),
    }
}

fn open_image(path: &str) -> Result<DynamicImage, String> {
    image::open(path).map_err(|error| format!("Failed to open image '{path}': {error}"))
}

fn save_rgba(img: &RgbaImage, path: &str) -> Result<u64, String> {
    let out_path = Path::new(path);
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create output directory: {error}"))?;
    }
    let dyn_img = DynamicImage::ImageRgba8(img.clone());
    let ext = out_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("jpg" | "jpeg") => {
            DynamicImage::ImageRgb8(dyn_img.to_rgb8())
                .save_with_format(out_path, ImageFormat::Jpeg)
                .map_err(|error| format!("Failed to save JPEG '{path}': {error}"))?;
        }
        Some("webp") => {
            dyn_img
                .save_with_format(out_path, ImageFormat::WebP)
                .map_err(|error| format!("Failed to save WebP '{path}': {error}"))?;
        }
        Some("bmp") => {
            dyn_img
                .save_with_format(out_path, ImageFormat::Bmp)
                .map_err(|error| format!("Failed to save BMP '{path}': {error}"))?;
        }
        _ => {
            dyn_img
                .save_with_format(out_path, ImageFormat::Png)
                .map_err(|error| format!("Failed to save PNG '{path}': {error}"))?;
        }
    }
    Ok(fs::metadata(out_path).map_or(0, |m| m.len()))
}

fn encode_png_bytes(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| format!("Failed to encode PNG: {error}"))?;
    let bytes = cursor.into_inner();
    if bytes.len() > INLINE_PNG_BYTES_MAX {
        return Err(format!(
            "Inline PNG exceeds 4 MiB ({} bytes); save to output path or resize/crop smaller",
            bytes.len()
        ));
    }
    Ok(bytes)
}

fn opaque_bbox(img: &RgbaImage, alpha_threshold: u8) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = img.dimensions();
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;
    for (x, y, px) in img.enumerate_pixels() {
        if px[3] > alpha_threshold {
            found = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if found {
        Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    } else {
        None
    }
}

fn color_within_tolerance(px: Rgba<u8>, target: Rgba<u8>, tolerance: u8) -> bool {
    px[0].abs_diff(target[0]) <= tolerance
        && px[1].abs_diff(target[1]) <= tolerance
        && px[2].abs_diff(target[2]) <= tolerance
}

fn op_info(path: &str) -> Result<ToolOutput, String> {
    let file_size = fs::metadata(path)
        .map_err(|error| format!("Cannot stat '{path}': {error}"))?
        .len();
    let img = open_image(path)?;
    let color_type = format!("{:?}", img.color());
    let has_alpha = img.color().has_alpha();
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let total = u64::from(w) * u64::from(h);
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut sum_a = 0u64;
    let mut transparent_pixels = 0u64;
    for px in rgba.pixels() {
        sum_r += u64::from(px[0]);
        sum_g += u64::from(px[1]);
        sum_b += u64::from(px[2]);
        sum_a += u64::from(px[3]);
        if px[3] == 0 {
            transparent_pixels += 1;
        }
    }
    let denom = total.max(1) as f64;
    let mean_r = sum_r as f64 / denom;
    let mean_g = sum_g as f64 / denom;
    let mean_b = sum_b as f64 / denom;
    let mean_luma = 0.2126 * mean_r + 0.7152 * mean_g + 0.0722 * mean_b;
    let corners = if w > 0 && h > 0 {
        json!({
            "top_left": rgba_hex(*rgba.get_pixel(0, 0)),
            "top_right": rgba_hex(*rgba.get_pixel(w - 1, 0)),
            "bottom_left": rgba_hex(*rgba.get_pixel(0, h - 1)),
            "bottom_right": rgba_hex(*rgba.get_pixel(w - 1, h - 1))
        })
    } else {
        Value::Null
    };
    let bbox = opaque_bbox(&rgba, 0)
        .map(|(x, y, bw, bh)| json!({ "x": x, "y": y, "width": bw, "height": bh }));
    Ok(ToolOutput {
        metadata: json!({
            "path": path,
            "width": w,
            "height": h,
            "color_type": color_type,
            "has_alpha": has_alpha,
            "file_size_bytes": file_size,
            "transparent_pixels": transparent_pixels,
            "opaque_bbox": bbox,
            "corners": corners,
            "mean_rgba": [
                (mean_r * 10.0).round() / 10.0,
                (mean_g * 10.0).round() / 10.0,
                (mean_b * 10.0).round() / 10.0,
                ((sum_a as f64 / denom) * 10.0).round() / 10.0
            ],
            "mean_luminance": (mean_luma * 10.0).round() / 10.0
        }),
        inline_png: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn op_crop(
    path: &str,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    normalized: bool,
    scale: f64,
    filter: ResizeFilter,
    output: Option<String>,
    inline: Option<bool>,
) -> Result<ToolOutput, String> {
    if !scale.is_finite() || !(0.05..=16.0).contains(&scale) {
        return Err("scale must be in 0.05..=16.0".into());
    }
    let img = open_image(path)?;
    let (img_w, img_h) = img.dimensions();
    let (px_x, px_y, px_w, px_h) = if normalized {
        (
            (x.clamp(0.0, 1.0) * f64::from(img_w)).round() as u32,
            (y.clamp(0.0, 1.0) * f64::from(img_h)).round() as u32,
            (width.clamp(0.0, 1.0) * f64::from(img_w)).round() as u32,
            (height.clamp(0.0, 1.0) * f64::from(img_h)).round() as u32,
        )
    } else {
        (
            x.max(0.0).round() as u32,
            y.max(0.0).round() as u32,
            width.max(0.0).round() as u32,
            height.max(0.0).round() as u32,
        )
    };
    if px_x >= img_w || px_y >= img_h {
        return Err(format!(
            "Crop origin ({px_x}, {px_y}) is outside image bounds ({img_w}x{img_h})"
        ));
    }
    let clamped_w = px_w.min(img_w - px_x);
    let clamped_h = px_h.min(img_h - px_y);
    if clamped_w == 0 || clamped_h == 0 {
        return Err("Crop width and height must be positive".into());
    }

    let rgba = img.to_rgba8();
    let mut cropped = imageops::crop_imm(&rgba, px_x, px_y, clamped_w, clamped_h).to_image();
    if (scale - 1.0).abs() > f64::EPSILON {
        let out_w = ((f64::from(clamped_w) * scale).round() as u32).clamp(1, OUTPUT_DIMENSION_MAX);
        let out_h = ((f64::from(clamped_h) * scale).round() as u32).clamp(1, OUTPUT_DIMENSION_MAX);
        cropped = imageops::resize(&cropped, out_w, out_h, filter.to_image_filter());
    }

    let saved_bytes = match output.as_deref() {
        Some(dest) => Some(save_rgba(&cropped, dest)?),
        None => None,
    };
    let want_inline = inline.unwrap_or(output.is_none());
    let inline_png = if want_inline {
        Some(encode_png_bytes(&cropped)?)
    } else {
        None
    };

    Ok(ToolOutput {
        metadata: json!({
            "source_dimensions": [img_w, img_h],
            "crop_box": { "x": px_x, "y": px_y, "width": clamped_w, "height": clamped_h },
            "output_dimensions": [cropped.width(), cropped.height()],
            "output": output,
            "output_bytes": saved_bytes,
            "inline": want_inline
        }),
        inline_png,
    })
}

fn op_resize(
    path: &str,
    width: Option<u32>,
    height: Option<u32>,
    fit: FitMode,
    filter: ResizeFilter,
    output: &str,
    inline: bool,
) -> Result<ToolOutput, String> {
    let img = open_image(path)?;
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err("Source image has zero dimensions".into());
    }
    let (target_w, target_h) = match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (
            w,
            ((f64::from(src_h) * f64::from(w) / f64::from(src_w)).round() as u32).max(1),
        ),
        (None, Some(h)) => (
            ((f64::from(src_w) * f64::from(h) / f64::from(src_h)).round() as u32).max(1),
            h,
        ),
        (None, None) => return Err("Provide at least width or height".into()),
    };
    if target_w == 0
        || target_h == 0
        || target_w > OUTPUT_DIMENSION_MAX
        || target_h > OUTPUT_DIMENSION_MAX
    {
        return Err(format!(
            "Target dimensions must be in 1..={OUTPUT_DIMENSION_MAX}"
        ));
    }

    let rgba = img.to_rgba8();
    let f = filter.to_image_filter();
    let resized = match fit {
        FitMode::Exact => imageops::resize(&rgba, target_w, target_h, f),
        FitMode::Contain => {
            let scale = (f64::from(target_w) / f64::from(src_w))
                .min(f64::from(target_h) / f64::from(src_h));
            let rw = ((f64::from(src_w) * scale).round() as u32).clamp(1, target_w);
            let rh = ((f64::from(src_h) * scale).round() as u32).clamp(1, target_h);
            imageops::resize(&rgba, rw, rh, f)
        }
        FitMode::Cover => {
            let scale = (f64::from(target_w) / f64::from(src_w))
                .max(f64::from(target_h) / f64::from(src_h));
            let rw = ((f64::from(src_w) * scale).round() as u32).max(target_w);
            let rh = ((f64::from(src_h) * scale).round() as u32).max(target_h);
            let scaled = imageops::resize(&rgba, rw, rh, f);
            let cx = (rw - target_w) / 2;
            let cy = (rh - target_h) / 2;
            imageops::crop_imm(&scaled, cx, cy, target_w, target_h).to_image()
        }
    };

    let saved_bytes = save_rgba(&resized, output)?;
    let inline_png = if inline {
        Some(encode_png_bytes(&resized)?)
    } else {
        None
    };

    Ok(ToolOutput {
        metadata: json!({
            "source_dimensions": [src_w, src_h],
            "output_dimensions": [resized.width(), resized.height()],
            "output": output,
            "output_bytes": saved_bytes
        }),
        inline_png,
    })
}

#[allow(clippy::too_many_arguments)]
fn op_diff(
    path_a: &str,
    path_b: &str,
    amplify: u8,
    threshold: u8,
    side_by_side: bool,
    output: Option<String>,
    inline: bool,
) -> Result<ToolOutput, String> {
    let img_a = open_image(path_a)?.to_rgba8();
    let img_b = open_image(path_b)?.to_rgba8();
    if img_a.dimensions() != img_b.dimensions() {
        return Err(format!(
            "Dimension mismatch: {:?} vs {:?}",
            img_a.dimensions(),
            img_b.dimensions()
        ));
    }
    let (w, h) = img_a.dimensions();
    let amp = amplify.max(1);
    let need_visual = output.is_some() || inline;
    let mut diff_img = if need_visual {
        Some(RgbaImage::new(w, h))
    } else {
        None
    };

    let mut sum_abs = 0u64;
    let mut sum_sq = 0u64;
    let mut max_diff = 0u8;
    let mut changed_pixels = 0u64;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..h {
        for x in 0..w {
            let a = *img_a.get_pixel(x, y);
            let b = *img_b.get_pixel(x, y);
            let dr = a[0].abs_diff(b[0]);
            let dg = a[1].abs_diff(b[1]);
            let db = a[2].abs_diff(b[2]);
            let da = a[3].abs_diff(b[3]);
            let pixel_max = dr.max(dg).max(db).max(da);
            max_diff = max_diff.max(pixel_max);
            sum_abs += u64::from(dr) + u64::from(dg) + u64::from(db);
            sum_sq += u64::from(dr) * u64::from(dr)
                + u64::from(dg) * u64::from(dg)
                + u64::from(db) * u64::from(db);
            if pixel_max > threshold {
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            if let Some(out) = diff_img.as_mut() {
                if pixel_max > threshold {
                    let intensity = pixel_max.saturating_mul(amp);
                    let r = intensity.max(80);
                    let g = (u16::from(dg).saturating_mul(u16::from(amp))).min(255) as u8;
                    let bl = (u16::from(db).saturating_mul(u16::from(amp))).min(255) as u8;
                    out.put_pixel(x, y, Rgba([r, g, bl, 255]));
                } else {
                    // Dimmed grayscale context so changed areas stand out immediately.
                    let gray = ((u16::from(a[0]) + u16::from(a[1]) + u16::from(a[2])) / 12) as u8;
                    out.put_pixel(x, y, Rgba([gray, gray, gray, 255]));
                }
            }
        }
    }

    let total_pixels = u64::from(w) * u64::from(h);
    let channels = (total_pixels * 3).max(1) as f64;
    let mae = sum_abs as f64 / channels;
    let mse = sum_sq as f64 / channels;
    let rmse = mse.sqrt();
    let psnr_db = if mse == 0.0 {
        None
    } else {
        Some((20.0 * (255.0_f64 / rmse).log10() * 100.0).round() / 100.0)
    };
    let changed_pct = if total_pixels == 0 {
        0.0
    } else {
        ((changed_pixels as f64 / total_pixels as f64) * 10000.0).round() / 100.0
    };
    let changed_bbox = if changed_pixels > 0 {
        Some(json!({
            "x": min_x,
            "y": min_y,
            "width": max_x - min_x + 1,
            "height": max_y - min_y + 1
        }))
    } else {
        None
    };

    let final_visual = diff_img.map(|diff| {
        if side_by_side {
            let pad = 4u32;
            let total_w = w.saturating_mul(3).saturating_add(pad * 2);
            let mut canvas = RgbaImage::from_pixel(total_w, h, Rgba([24, 24, 24, 255]));
            imageops::overlay(&mut canvas, &img_a, 0, 0);
            imageops::overlay(&mut canvas, &img_b, i64::from(w + pad), 0);
            imageops::overlay(&mut canvas, &diff, i64::from((w + pad) * 2), 0);
            canvas
        } else {
            diff
        }
    });

    let saved_bytes = match (output.as_deref(), final_visual.as_ref()) {
        (Some(dest), Some(vis)) => Some(save_rgba(vis, dest)?),
        _ => None,
    };
    let inline_png = match (inline, final_visual.as_ref()) {
        (true, Some(vis)) => Some(encode_png_bytes(vis)?),
        _ => None,
    };

    Ok(ToolOutput {
        metadata: json!({
            "dimensions": [w, h],
            "identical": changed_pixels == 0 && max_diff == 0,
            "mae": (mae * 1000.0).round() / 1000.0,
            "rmse": (rmse * 1000.0).round() / 1000.0,
            "psnr_db": psnr_db,
            "max_channel_diff": max_diff,
            "changed_pixels": changed_pixels,
            "total_pixels": total_pixels,
            "changed_pct": changed_pct,
            "changed_bbox": changed_bbox,
            "output": output,
            "output_bytes": saved_bytes
        }),
        inline_png,
    })
}

#[allow(clippy::too_many_arguments)]
fn op_grid(
    paths: &[String],
    columns: Option<u32>,
    padding: u32,
    background: &str,
    cell_width: Option<u32>,
    cell_height: Option<u32>,
    output: Option<String>,
    inline: Option<bool>,
) -> Result<ToolOutput, String> {
    if paths.is_empty() || paths.len() > 64 {
        return Err("paths must contain 1..=64 images".into());
    }
    let bg = parse_hex_color(background)?;
    let mut loaded: Vec<RgbaImage> = Vec::with_capacity(paths.len());
    let mut max_w = 0u32;
    let mut max_h = 0u32;
    for path in paths {
        let img = open_image(path)?.to_rgba8();
        max_w = max_w.max(img.width());
        max_h = max_h.max(img.height());
        loaded.push(img);
    }
    let cell_w = cell_width.unwrap_or(max_w).clamp(1, OUTPUT_DIMENSION_MAX);
    let cell_h = cell_height.unwrap_or(max_h).clamp(1, OUTPUT_DIMENSION_MAX);
    let cols = columns
        .unwrap_or_else(|| (paths.len() as f64).sqrt().ceil() as u32)
        .clamp(1, paths.len() as u32);
    let rows = (paths.len() as u32).div_ceil(cols);
    let canvas_w = cols
        .saturating_mul(cell_w)
        .saturating_add(padding.saturating_mul(cols + 1));
    let canvas_h = rows
        .saturating_mul(cell_h)
        .saturating_add(padding.saturating_mul(rows + 1));
    if canvas_w > OUTPUT_DIMENSION_MAX || canvas_h > OUTPUT_DIMENSION_MAX {
        return Err(format!(
            "Grid canvas {canvas_w}x{canvas_h} exceeds {OUTPUT_DIMENSION_MAX}px max; specify smaller cell_width/cell_height"
        ));
    }

    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, bg);
    for (idx, img) in loaded.into_iter().enumerate() {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let fitted = if img.width() == cell_w && img.height() == cell_h {
            img
        } else {
            let scale = (f64::from(cell_w) / f64::from(img.width()))
                .min(f64::from(cell_h) / f64::from(img.height()));
            let rw = ((f64::from(img.width()) * scale).round() as u32).clamp(1, cell_w);
            let rh = ((f64::from(img.height()) * scale).round() as u32).clamp(1, cell_h);
            imageops::resize(&img, rw, rh, FilterType::Lanczos3)
        };
        let x = padding + col * (cell_w + padding) + (cell_w - fitted.width()) / 2;
        let y = padding + row * (cell_h + padding) + (cell_h - fitted.height()) / 2;
        imageops::overlay(&mut canvas, &fitted, i64::from(x), i64::from(y));
    }

    let saved_bytes = match output.as_deref() {
        Some(dest) => Some(save_rgba(&canvas, dest)?),
        None => None,
    };
    let want_inline = inline.unwrap_or(output.is_none());
    let inline_png = if want_inline {
        Some(encode_png_bytes(&canvas)?)
    } else {
        None
    };

    Ok(ToolOutput {
        metadata: json!({
            "count": paths.len(),
            "columns": cols,
            "rows": rows,
            "cell_dimensions": [cell_w, cell_h],
            "output_dimensions": [canvas_w, canvas_h],
            "output": output,
            "output_bytes": saved_bytes,
            "inline": want_inline
        }),
        inline_png,
    })
}

#[allow(clippy::too_many_arguments)]
fn op_remove_bg(
    path: &str,
    tolerance: u8,
    color: Option<String>,
    trim: bool,
    pad: u32,
    size: Option<u32>,
    output: &str,
    inline: bool,
) -> Result<ToolOutput, String> {
    let mut img = open_image(path)?.to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err("Source image has zero dimensions".into());
    }
    let target = match color.as_deref().map(str::trim) {
        None | Some("") | Some("auto") => *img.get_pixel(0, 0),
        Some(hex) => parse_hex_color(hex)?,
    };

    let total = (w as usize) * (h as usize);
    let mut visited = vec![false; total];
    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();

    let enqueue_if_match = |img: &RgbaImage,
                            x: u32,
                            y: u32,
                            visited: &mut [bool],
                            queue: &mut VecDeque<(u32, u32)>| {
        let idx = (y as usize) * (w as usize) + (x as usize);
        if !visited[idx] && color_within_tolerance(*img.get_pixel(x, y), target, tolerance) {
            visited[idx] = true;
            queue.push_back((x, y));
        }
    };

    for x in 0..w {
        enqueue_if_match(&img, x, 0, &mut visited, &mut queue);
        enqueue_if_match(&img, x, h - 1, &mut visited, &mut queue);
    }
    for y in 0..h {
        enqueue_if_match(&img, 0, y, &mut visited, &mut queue);
        enqueue_if_match(&img, w - 1, y, &mut visited, &mut queue);
    }

    let mut cleared = 0u64;
    while let Some((x, y)) = queue.pop_front() {
        img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
        cleared += 1;
        if x > 0 {
            enqueue_if_match(&img, x - 1, y, &mut visited, &mut queue);
        }
        if x + 1 < w {
            enqueue_if_match(&img, x + 1, y, &mut visited, &mut queue);
        }
        if y > 0 {
            enqueue_if_match(&img, x, y - 1, &mut visited, &mut queue);
        }
        if y + 1 < h {
            enqueue_if_match(&img, x, y + 1, &mut visited, &mut queue);
        }
    }

    let mut result = if trim {
        if let Some((bx, by, bw, bh)) = opaque_bbox(&img, 0) {
            imageops::crop_imm(&img, bx, by, bw, bh).to_image()
        } else {
            img
        }
    } else {
        img
    };

    if pad > 0 {
        let nw = result.width().saturating_add(pad * 2);
        let nh = result.height().saturating_add(pad * 2);
        if nw > OUTPUT_DIMENSION_MAX || nh > OUTPUT_DIMENSION_MAX {
            return Err("Padded dimensions exceed maximum".into());
        }
        let mut padded = RgbaImage::from_pixel(nw, nh, Rgba([0, 0, 0, 0]));
        imageops::overlay(&mut padded, &result, i64::from(pad), i64::from(pad));
        result = padded;
    }

    if let Some(sq) = size {
        let sq = sq.clamp(1, OUTPUT_DIMENSION_MAX);
        let scale = (f64::from(sq) / f64::from(result.width().max(1)))
            .min(f64::from(sq) / f64::from(result.height().max(1)));
        let rw = ((f64::from(result.width()) * scale).round() as u32).clamp(1, sq);
        let rh = ((f64::from(result.height()) * scale).round() as u32).clamp(1, sq);
        let resized = imageops::resize(&result, rw, rh, FilterType::Lanczos3);
        let mut canvas = RgbaImage::from_pixel(sq, sq, Rgba([0, 0, 0, 0]));
        imageops::overlay(
            &mut canvas,
            &resized,
            i64::from((sq - rw) / 2),
            i64::from((sq - rh) / 2),
        );
        result = canvas;
    }

    let saved_bytes = save_rgba(&result, output)?;
    let inline_png = if inline {
        Some(encode_png_bytes(&result)?)
    } else {
        None
    };

    Ok(ToolOutput {
        metadata: json!({
            "target_color": rgba_hex(target),
            "tolerance": tolerance,
            "cleared_pixels": cleared,
            "output_dimensions": [result.width(), result.height()],
            "output": output,
            "output_bytes": saved_bytes
        }),
        inline_png,
    })
}

fn op_sample(path: &str, points: &[Point], region: Option<Region>) -> Result<ToolOutput, String> {
    let img = open_image(path)?.to_rgba8();
    let (w, h) = img.dimensions();
    let mut point_results = Vec::with_capacity(points.len());
    for pt in points {
        if pt.x >= w || pt.y >= h {
            return Err(format!(
                "Point ({}, {}) is outside image bounds ({w}x{h})",
                pt.x, pt.y
            ));
        }
        let px = *img.get_pixel(pt.x, pt.y);
        point_results.push(json!({
            "x": pt.x,
            "y": pt.y,
            "rgba": [px[0], px[1], px[2], px[3]],
            "hex": rgba_hex(px)
        }));
    }

    let region_result = if let Some(r) = region {
        if r.x >= w || r.y >= h || r.width == 0 || r.height == 0 {
            return Err(format!(
                "Invalid region ({}, {}, {}x{}) for image bounds ({w}x{h})",
                r.x, r.y, r.width, r.height
            ));
        }
        let end_x = (r.x + r.width).min(w);
        let end_y = (r.y + r.height).min(h);
        let mut min_c = [255u8; 4];
        let mut max_c = [0u8; 4];
        let mut sum = [0u64; 4];
        let mut count = 0u64;
        for y in r.y..end_y {
            for x in r.x..end_x {
                let px = *img.get_pixel(x, y);
                for c in 0..4 {
                    min_c[c] = min_c[c].min(px[c]);
                    max_c[c] = max_c[c].max(px[c]);
                    sum[c] += u64::from(px[c]);
                }
                count += 1;
            }
        }
        let denom = count.max(1) as f64;
        Some(json!({
            "x": r.x,
            "y": r.y,
            "width": end_x - r.x,
            "height": end_y - r.y,
            "pixels": count,
            "min_rgba": min_c,
            "max_rgba": max_c,
            "mean_rgba": [
                ((sum[0] as f64 / denom) * 10.0).round() / 10.0,
                ((sum[1] as f64 / denom) * 10.0).round() / 10.0,
                ((sum[2] as f64 / denom) * 10.0).round() / 10.0,
                ((sum[3] as f64 / denom) * 10.0).round() / 10.0
            ]
        }))
    } else {
        None
    };

    Ok(ToolOutput {
        metadata: json!({
            "dimensions": [w, h],
            "points": point_results,
            "region": region_result
        }),
        inline_png: None,
    })
}

fn dispatch(args: Value) -> Result<ToolOutput, String> {
    let parsed: ImageArgs = serde_json::from_value(args)
        .map_err(|error| format!("Invalid image arguments: {error}"))?;
    match parsed {
        ImageArgs::Info { path } => op_info(&path),
        ImageArgs::Crop {
            path,
            x,
            y,
            width,
            height,
            normalized,
            scale,
            filter,
            output,
            inline,
        } => op_crop(
            &path, x, y, width, height, normalized, scale, filter, output, inline,
        ),
        ImageArgs::Resize {
            path,
            width,
            height,
            fit,
            filter,
            output,
            inline,
        } => op_resize(&path, width, height, fit, filter, &output, inline),
        ImageArgs::Diff {
            path_a,
            path_b,
            amplify,
            threshold,
            side_by_side,
            output,
            inline,
        } => op_diff(
            &path_a,
            &path_b,
            amplify,
            threshold,
            side_by_side,
            output,
            inline,
        ),
        ImageArgs::Grid {
            paths,
            columns,
            padding,
            background,
            cell_width,
            cell_height,
            output,
            inline,
        } => op_grid(
            &paths,
            columns,
            padding,
            &background,
            cell_width,
            cell_height,
            output,
            inline,
        ),
        ImageArgs::RemoveBg {
            path,
            tolerance,
            color,
            trim,
            pad,
            size,
            output,
            inline,
        } => op_remove_bg(&path, tolerance, color, trim, pad, size, &output, inline),
        ImageArgs::Sample {
            path,
            points,
            region,
        } => op_sample(&path, &points, region),
    }
}

fn tool_definitions() -> Value {
    let schema: Value = serde_json::from_str(
        r#"{
          "type": "object",
          "properties": {
            "operation": {
              "type": "string",
              "enum": ["info", "crop", "resize", "diff", "grid", "remove_bg", "sample"],
              "description": "Image operation to perform."
            },
            "path": { "type": "string", "description": "Source image path (PNG/JPEG/WebP/BMP/GIF)." },
            "path_a": { "type": "string", "description": "First image path (for diff)." },
            "path_b": { "type": "string", "description": "Second image path (for diff)." },
            "paths": { "type": "array", "items": { "type": "string" }, "description": "Input image paths (for grid)." },
            "output": { "type": "string", "description": "Output file path (format inferred from extension, defaults to PNG)." },
            "inline": { "type": "boolean", "description": "Return resulting image inline as an MCP image block (default true for crop/grid without output, false otherwise)." },
            "x": { "type": "number", "description": "Crop left coordinate (pixels, or 0..1 if normalized=true)." },
            "y": { "type": "number", "description": "Crop top coordinate (pixels, or 0..1 if normalized=true)." },
            "width": { "type": "number", "description": "Width in pixels (or 0..1 for normalized crop)." },
            "height": { "type": "number", "description": "Height in pixels (or 0..1 for normalized crop)." },
            "normalized": { "type": "boolean", "description": "Interpret crop x/y/width/height as 0..1 fractions." },
            "scale": { "type": "number", "description": "Optional crop upscale/downscale factor (0.05..16.0, default 1.0)." },
            "fit": { "type": "string", "enum": ["exact", "contain", "cover"], "description": "Resize fit mode (default exact)." },
            "filter": { "type": "string", "enum": ["lanczos3", "nearest", "triangle"], "description": "Resampling filter (default lanczos3)." },
            "amplify": { "type": "integer", "minimum": 1, "maximum": 64, "description": "Diff heatmap amplification factor (default 4)." },
            "threshold": { "type": "integer", "minimum": 0, "maximum": 255, "description": "Per-channel diff threshold to ignore noise (default 0)." },
            "side_by_side": { "type": "boolean", "description": "Render [A | B | Diff] side-by-side comparison for diff." },
            "columns": { "type": "integer", "minimum": 1, "description": "Number of columns for grid." },
            "padding": { "type": "integer", "minimum": 0, "description": "Pixel padding between grid cells (default 4)." },
            "background": { "type": "string", "description": "Grid background hex color (default #181818)." },
            "cell_width": { "type": "integer", "minimum": 1, "description": "Grid cell width in pixels." },
            "cell_height": { "type": "integer", "minimum": 1, "description": "Grid cell height in pixels." },
            "tolerance": { "type": "integer", "minimum": 0, "maximum": 255, "description": "Per-channel background color tolerance for remove_bg (default 24)." },
            "color": { "type": "string", "description": "Background hex color for remove_bg, or 'auto' to sample top-left corner." },
            "trim": { "type": "boolean", "description": "Tightly trim transparent borders after remove_bg." },
            "pad": { "type": "integer", "minimum": 0, "description": "Transparent padding in pixels after remove_bg trim." },
            "size": { "type": "integer", "minimum": 1, "description": "Fit into square size x size canvas after remove_bg." },
            "points": {
              "type": "array",
              "items": {
                "type": "object",
                "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
                "required": ["x", "y"]
              },
              "description": "Pixel coordinates to sample."
            },
            "region": {
              "type": "object",
              "properties": {
                "x": { "type": "integer" },
                "y": { "type": "integer" },
                "width": { "type": "integer" },
                "height": { "type": "integer" }
              },
              "required": ["x", "y", "width", "height"],
              "description": "Region to compute min/mean/max RGBA stats."
            }
          },
          "required": ["operation"]
        }"#,
    )
    .unwrap_or_else(|_| json!({ "type": "object" }));

    json!({
        "tools": [
            {
                "name": "image",
                "description": "Fast native Rust image inspection, cropping/zooming, Lanczos resizing, pixel diffing (MAE/RMSE/PSNR/changed bbox + visual heatmap or side-by-side), contact-sheet grids, flood-fill background removal, and pixel sampling. Can return cropped/diffed/stitched PNGs inline without spawning nix-shell/ImageMagick/ffmpeg/PIL.",
                "inputSchema": schema
            }
        ]
    })
}

fn handle_mcp_line(line: &[u8]) -> Option<Value> {
    let trimmed = line
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |start| &line[start..]);
    if trimmed.is_empty() {
        return None;
    }
    let message: RpcMessage = match serde_json::from_slice(trimmed) {
        Ok(msg) => msg,
        Err(error) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {error}") }
            }));
        }
    };
    let id = message.id?;
    let method = message.method.as_deref().unwrap_or("");
    let reply = match method {
        "initialize" => {
            let protocol = message
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_DEFAULT);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "pi-image", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": tool_definitions() }),
        "tools/call" => {
            let name = message
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "image" {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("Unknown tool: {name}") }
                })
            } else {
                let args = message
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let started = Instant::now();
                match dispatch(args) {
                    Ok(mut out) => {
                        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                        if let Some(obj) = out.metadata.as_object_mut() {
                            obj.insert(
                                "elapsed_ms".into(),
                                json!((elapsed_ms * 10.0).round() / 10.0),
                            );
                        }
                        let text = serde_json::to_string_pretty(&out.metadata)
                            .unwrap_or_else(|_| out.metadata.to_string());
                        let mut content = vec![json!({ "type": "text", "text": text })];
                        if let Some(png) = out.inline_png {
                            content.push(json!({
                                "type": "image",
                                "mimeType": "image/png",
                                "data": base64_encode(&png)
                            }));
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": content,
                                "isError": false
                            }
                        })
                    }
                    Err(error) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": error }],
                            "isError": true
                        }
                    }),
                }
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }),
    };
    Some(reply)
}

fn serve_mcp() -> io::Result<()> {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take((REQUEST_BYTES_MAX + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let reply = if read > REQUEST_BYTES_MAX || line.last() != Some(&b'\n') {
            Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Request exceeds 512 KiB" }
            }))
        } else {
            handle_mcp_line(&line)
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut stdout, &reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn main() {
    if std::env::args().any(|arg| arg == "--mcp") {
        if let Err(error) = serve_mcp() {
            eprintln!("pi-image: mcp failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    let mut raw = Vec::new();
    if io::stdin()
        .lock()
        .take((REQUEST_BYTES_MAX + 1) as u64)
        .read_to_end(&mut raw)
        .is_err()
    {
        eprintln!("pi-image: failed to read stdin");
        std::process::exit(1);
    }
    let result = serde_json::from_slice::<Value>(&raw)
        .map_err(|error| format!("Invalid JSON: {error}"))
        .and_then(dispatch);
    let mut stdout = io::stdout().lock();
    let payload = match result {
        Ok(out) => json!({ "ok": true, "result": out.metadata }),
        Err(error) => json!({ "ok": false, "error": error }),
    };
    let _ = serde_json::to_writer(&mut stdout, &payload);
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_png(path: &Path, img: &RgbaImage) -> Result<(), Box<dyn std::error::Error>> {
        DynamicImage::ImageRgba8(img.clone()).save_with_format(path, ImageFormat::Png)?;
        Ok(())
    }

    #[test]
    fn info_crop_resize_diff_grid_remove_bg_and_sample() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path_a = dir.path().join("a.png");
        let path_b = dir.path().join("b.png");

        // 16x16 white background with a centered 8x8 red square.
        let mut img_a = RgbaImage::from_pixel(16, 16, Rgba([255, 255, 255, 255]));
        for y in 4..12 {
            for x in 4..12 {
                img_a.put_pixel(x, y, Rgba([220, 20, 20, 255]));
            }
        }
        let mut img_b = img_a.clone();
        img_b.put_pixel(6, 6, Rgba([20, 220, 20, 255]));
        write_test_png(&path_a, &img_a)?;
        write_test_png(&path_b, &img_b)?;

        let info = dispatch(json!({ "operation": "info", "path": path_a }))?;
        assert_eq!(info.metadata["width"], 16);
        assert_eq!(info.metadata["corners"]["top_left"], "#ffffffff");

        // Normalized crop with inline PNG output.
        let crop = dispatch(json!({
            "operation": "crop",
            "path": path_a,
            "x": 0.25, "y": 0.25, "width": 0.5, "height": 0.5,
            "normalized": true,
            "scale": 2.0,
            "filter": "nearest"
        }))?;
        assert_eq!(crop.metadata["output_dimensions"], json!([16, 16]));
        assert!(crop.inline_png.is_some());

        // Pixel diff detects exact 1 changed pixel and bounding box.
        let diff_out = dir.path().join("diff.png");
        let diff = dispatch(json!({
            "operation": "diff",
            "path_a": path_a,
            "path_b": path_b,
            "side_by_side": true,
            "output": diff_out,
            "inline": true
        }))?;
        assert_eq!(diff.metadata["identical"], false);
        assert_eq!(diff.metadata["changed_pixels"], 1);
        assert_eq!(
            diff.metadata["changed_bbox"],
            json!({ "x": 6, "y": 6, "width": 1, "height": 1 })
        );
        assert!(diff.inline_png.is_some());
        assert!(diff_out.is_file());

        // Flood-fill remove_bg + trim + square size.
        let icon_out = dir.path().join("icon.png");
        let bg = dispatch(json!({
            "operation": "remove_bg",
            "path": path_a,
            "tolerance": 16,
            "trim": true,
            "pad": 2,
            "size": 32,
            "output": icon_out
        }))?;
        assert_eq!(bg.metadata["output_dimensions"], json!([32, 32]));
        let loaded_icon = open_image(icon_out.to_str().ok_or("utf8")?)?.to_rgba8();
        assert_eq!(loaded_icon.get_pixel(0, 0)[3], 0);
        assert_eq!(loaded_icon.get_pixel(16, 16)[0], 220);

        // Grid stitching.
        let grid = dispatch(json!({
            "operation": "grid",
            "paths": [path_a, path_b],
            "columns": 2,
            "padding": 2
        }))?;
        assert_eq!(grid.metadata["output_dimensions"], json!([38, 20]));
        assert!(grid.inline_png.is_some());

        // Sample point & region.
        let sample = dispatch(json!({
            "operation": "sample",
            "path": path_a,
            "points": [{ "x": 0, "y": 0 }, { "x": 5, "y": 5 }],
            "region": { "x": 4, "y": 4, "width": 8, "height": 8 }
        }))?;
        assert_eq!(sample.metadata["points"][0]["hex"], "#ffffffff");
        assert_eq!(sample.metadata["points"][1]["hex"], "#dc1414ff");
        assert_eq!(sample.metadata["region"]["pixels"], 64);

        // MCP round-trip check.
        let list = handle_mcp_line(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .ok_or("missing list")?;
        assert_eq!(list["result"]["tools"][0]["name"], "image");
        Ok(())
    }
}
