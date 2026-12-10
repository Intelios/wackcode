//! Lightweight, anti-aliased time-series charts for Developer diagnostics.
//!
//! GPUI's vector paths pay a 5–7 ms window-sized 4× MSAA GPU pass per frame (`docs/gpui.md`), so
//! like `ring.rs` we rasterize each chart on the CPU into a small BGRA [`RenderImage`] at device
//! scale and keep a bounded LRU cache of the most recent chart bitmaps. A chart re-rasterizes only
//! when its samples, dimensions, scale factor or theme colours change (typically once per second
//! while monitoring), so painting between ticks is a single cached textured quad.
//!
//! Invariants:
//! - Evicted or cleared chart bitmaps are always released from GPUI's texture atlas via
//!   `window.drop_image` / `kept_images::release`, never leaked.
//! - Every colour comes from [`Theme`] tokens passed in by callers (zero raw colours here).
//! - Nothing here paints a GPUI `Path`.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::Arc,
};

use gpui::{App, Corners, Global, Hsla, IntoElement, RenderImage, Rgba, SharedString, Styled, Window, canvas, div, prelude::*, px};

use crate::{
    theme::Theme,
    typography::{Type, Typography},
};

/// Maximum cached chart bitmaps across the overlay and Developer page.
const KEPT: usize = 24;

/// One plotted series in a [`ChartSpec`].
#[derive(Clone, Debug)]
pub struct Series {
    pub label: &'static str,
    pub values: Vec<f32>,
    pub colour: Hsla,
    /// Peak opacity of the vertical area fill under the line (0 disables area fill).
    pub fill_alpha: f32,
}

/// Optional horizontal reference line (e.g. a 16.7 ms frame-budget guide).
#[derive(Clone, Copy, Debug)]
pub struct ReferenceLine {
    pub value: f32,
    pub label: &'static str,
    pub colour: Hsla,
}

/// Complete chart specification rendered by [`line_chart`].
#[derive(Clone, Debug)]
pub struct ChartSpec {
    pub title: &'static str,
    pub summary: SharedString,
    pub series: Vec<Series>,
    /// Explicit Y-axis ceiling; if `None`, computed nicely from the data.
    pub y_max: Option<f32>,
    /// Explicit Y-axis floor; if `None`, uses `0.0` (or zoomed min when `zoom_floor` is true).
    pub zoom_floor: bool,
    /// When true, round Y-axis ceiling/floor against binary units (1024-based B/KB/MB/GB).
    pub binary_scale: bool,
    pub min_ceiling: f32,
    pub format_y: fn(f32) -> String,
    pub x_start: SharedString,
    pub x_end: SharedString,
    pub reference: Option<ReferenceLine>,
    pub height: f32,
}

/// Renders a framed time-series line/area chart card with header, legend, Y-axis range labels,
/// time-window foot, and anti-aliased cached bitmap plot.
pub fn line_chart(spec: ChartSpec, theme: &Theme) -> impl IntoElement {
    let (y_min, y_max) = compute_y_range(&spec);
    let max_label = (spec.format_y)(y_max);
    let min_label = (spec.format_y)(y_min);
    let has_data = spec.series.iter().any(|s| !s.values.is_empty());
    let show_legend = spec.series.len() > 1 || spec.reference.is_some();

    let legend = show_legend.then(|| {
        let mut row = div().flex().items_center().justify_center().gap(px(8.));
        for series in &spec.series {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(div().size(px(6.)).rounded_full().bg(series.colour))
                    .child(div().typography(Type::Small).text_color(theme.text_dim).child(series.label)),
            );
        }
        if let Some(ref_line) = spec.reference {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(div().w(px(8.)).h(px(1.5)).rounded_full().bg(ref_line.colour))
                    .child(div().typography(Type::Small).text_color(theme.text_dim).child(ref_line.label)),
            );
        }
        row
    });

    let grid_colour = theme.border;
    let plot_height = spec.height;
    let plot_series = spec.series.clone();
    let plot_ref = spec.reference;
    let plot_canvas = canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            let scale = window.scale_factor().max(1.0);
            let width_px = (f32::from(bounds.size.width) * scale).round().clamp(16.0, 2400.0) as u32;
            let height_px = (f32::from(bounds.size.height) * scale).round().clamp(16.0, 800.0) as u32;
            let image = cached_plot(width_px, height_px, scale, y_min, y_max, &plot_series, plot_ref, grid_colour, window, cx);
            let _ = window.paint_image(bounds, Corners::all(px(6.)), image, 0, false);
        },
    )
    .size_full();

    let plot_box = div()
        .relative()
        .w_full()
        .h(px(plot_height))
        .rounded(px(8.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(plot_canvas)
        .when(!has_data, |well| {
            well.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .typography(Type::Small)
                    .text_color(theme.text_faint)
                    .child("Collecting samples…"),
            )
        })
        .when(has_data, |well| {
            well.child(
                div()
                    .absolute()
                    .top(px(3.))
                    .left(px(5.))
                    .px(px(3.))
                    .rounded(px(4.))
                    .bg(theme.window)
                    .typography(Type::Small)
                    .text_color(theme.text_faint)
                    .child(max_label),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(2.))
                    .left(px(5.))
                    .px(px(3.))
                    .rounded(px(4.))
                    .bg(theme.window)
                    .typography(Type::Small)
                    .text_color(theme.text_faint)
                    .child(min_label),
            )
        });

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.))
                .child(div().typography(Type::Small).text_color(theme.text_soft).child(spec.title))
                .child(div().flex_1())
                .child(div().typography(Type::Mono).text_color(theme.text_dim).child(spec.summary)),
        )
        .child(plot_box)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .typography(Type::Small)
                .text_color(theme.text_faint)
                .child(div().flex_none().child(spec.x_start))
                .child(div().flex_1().min_w_0().flex().justify_center().children(legend))
                .child(div().flex_none().child(spec.x_end)),
        )
}

fn compute_y_range(spec: &ChartSpec) -> (f32, f32) {
    let mut data_max = 0.0f32;
    let mut data_min = f32::INFINITY;
    for series in &spec.series {
        for &v in &series.values {
            if v.is_finite() {
                data_max = data_max.max(v);
                data_min = data_min.min(v);
            }
        }
    }
    if let Some(ref_line) = spec.reference {
        data_max = data_max.max(ref_line.value * 1.15);
    }
    let y_max = spec.y_max.unwrap_or_else(|| {
        let ceiling = data_max.max(spec.min_ceiling);
        if spec.binary_scale { nice_ceil_bytes(ceiling) } else { nice_ceil(ceiling) }
    });
    let y_min = if spec.zoom_floor && data_min.is_finite() && data_max > data_min && data_min > 0.0 {
        let pad = (data_max - data_min).max(data_max * 0.12);
        let raw_min = (data_min - pad * 0.35).max(0.0);
        let unit = if spec.binary_scale { binary_unit(y_max) } else { 1.0 };
        let span_u = ((y_max - raw_min) / unit).max(1.0);
        let step_u = nice_ceil(span_u / 4.0);
        ((raw_min / unit / step_u).floor() * step_u * unit).max(0.0)
    } else {
        0.0
    };
    let y_max = if y_max <= y_min { y_min + spec.min_ceiling.max(1.0) } else { y_max };
    (y_min, y_max)
}

fn binary_unit(bytes: f32) -> f32 {
    const KB: f32 = 1024.0;
    const MB: f32 = 1024.0 * 1024.0;
    const GB: f32 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= GB {
        GB
    } else if bytes >= MB {
        MB
    } else if bytes >= KB {
        KB
    } else {
        1.0
    }
}

/// Rounds a byte count up to a clean binary-unit tick (e.g. `428 MB` → `500 MB`, `1.2 GB` → `1.5 GB`).
fn nice_ceil_bytes(bytes: f32) -> f32 {
    if !bytes.is_finite() || bytes <= 0.0 {
        return 1.0;
    }
    let unit = binary_unit(bytes);
    nice_ceil(bytes / unit) * unit
}

/// Rounds `value` up to a clean 1 / 2 / 2.5 / 5 × 10^n tick for legible Y-axis labels.
fn nice_ceil(value: f32) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return 1.0;
    }
    let exp = value.log10().floor();
    let base = 10.0f32.powf(exp);
    let frac = value / base;
    let nice = if frac <= 1.0 {
        1.0
    } else if frac <= 1.5 {
        1.5
    } else if frac <= 2.0 {
        2.0
    } else if frac <= 2.5 {
        2.5
    } else if frac <= 3.0 {
        3.0
    } else if frac <= 4.0 {
        4.0
    } else if frac <= 5.0 {
        5.0
    } else if frac <= 6.0 {
        6.0
    } else if frac <= 8.0 {
        8.0
    } else {
        10.0
    };
    nice * base
}

/// Bounded LRU cache of rasterized chart bitmaps, most recently used last.
#[derive(Default)]
struct Charts(Vec<(u64, Arc<RenderImage>)>);

impl Global for Charts {}

/// `(cached_charts, capacity)` for Developer diagnostics.
pub fn cache_stats(cx: &App) -> (usize, usize) {
    (cx.try_global::<Charts>().map_or(0, |c| c.0.len()), KEPT)
}

/// Evicts every cached chart texture from the GPU atlas.
pub fn clear_cache(cx: &mut App) -> usize {
    if !cx.has_global::<Charts>() {
        return 0;
    }
    let freed: Vec<Arc<RenderImage>> = cx.default_global::<Charts>().0.drain(..).map(|(_, img)| img).collect();
    let count = freed.len();
    for image in freed {
        crate::kept_images::release(image, cx);
    }
    count
}

#[allow(clippy::too_many_arguments)]
fn cached_plot(
    width_px: u32,
    height_px: u32,
    scale: f32,
    y_min: f32,
    y_max: f32,
    series: &[Series],
    reference: Option<ReferenceLine>,
    grid_colour: Hsla,
    window: &mut Window,
    cx: &mut App,
) -> Arc<RenderImage> {
    let key = plot_hash(width_px, height_px, scale, y_min, y_max, series, reference, grid_colour);
    let charts = cx.default_global::<Charts>();
    if let Some(index) = charts.0.iter().position(|(k, _)| *k == key) {
        let entry = charts.0.remove(index);
        let image = entry.1.clone();
        charts.0.push(entry);
        return image;
    }
    let image = Arc::new(RenderImage::new([image::Frame::new(rasterize(
        width_px,
        height_px,
        scale,
        y_min,
        y_max,
        series,
        reference,
        grid_colour,
    ))]));
    charts.0.push((key, image.clone()));
    if charts.0.len() > KEPT {
        let (_, old) = charts.0.remove(0);
        let _ = window.drop_image(old);
    }
    image
}

#[allow(clippy::too_many_arguments)]
fn plot_hash(
    width_px: u32,
    height_px: u32,
    scale: f32,
    y_min: f32,
    y_max: f32,
    series: &[Series],
    reference: Option<ReferenceLine>,
    grid_colour: Hsla,
) -> u64 {
    let mut h = DefaultHasher::new();
    width_px.hash(&mut h);
    height_px.hash(&mut h);
    scale.to_bits().hash(&mut h);
    y_min.to_bits().hash(&mut h);
    y_max.to_bits().hash(&mut h);
    hash_colour(Rgba::from(grid_colour), &mut h);
    for s in series {
        s.values.len().hash(&mut h);
        hash_colour(Rgba::from(s.colour), &mut h);
        s.fill_alpha.to_bits().hash(&mut h);
        for &v in &s.values {
            v.to_bits().hash(&mut h);
        }
    }
    if let Some(r) = reference {
        r.value.to_bits().hash(&mut h);
        hash_colour(Rgba::from(r.colour), &mut h);
    }
    h.finish()
}

fn hash_colour(c: Rgba, h: &mut DefaultHasher) {
    c.r.to_bits().hash(h);
    c.g.to_bits().hash(h);
    c.b.to_bits().hash(h);
    c.a.to_bits().hash(h);
}

#[allow(clippy::too_many_arguments)]
fn rasterize(
    width: u32,
    height: u32,
    scale: f32,
    y_min: f32,
    y_max: f32,
    series: &[Series],
    reference: Option<ReferenceLine>,
    grid_colour: Hsla,
) -> image::RgbaImage {
    let mut img = image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 0, 0]));
    let pad_left = 6.0 * scale;
    let pad_right = 8.0 * scale;
    let pad_top = 8.0 * scale;
    let pad_bottom = 6.0 * scale;
    let plot_w = (width as f32 - pad_left - pad_right).max(4.0);
    let plot_h = (height as f32 - pad_top - pad_bottom).max(4.0);
    let y_span = (y_max - y_min).max(1e-4);

    let y_of = |value: f32| -> f32 {
        let norm = ((value - y_min) / y_span).clamp(0.0, 1.0);
        pad_top + (1.0 - norm) * plot_h
    };

    // 1. Subtle horizontal gridlines (25%, 50%, 75%).
    let grid = Rgba::from(grid_colour);
    for frac in [0.25f32, 0.50, 0.75] {
        let gy = (pad_top + frac * plot_h).round() as i32;
        if gy >= 0 && (gy as u32) < height {
            for x in (pad_left as u32)..((pad_left + plot_w) as u32).min(width) {
                blend_pixel(&mut img, x, gy as u32, grid, 0.45);
            }
        }
    }

    // 2. Optional dashed reference line (e.g. 16.7 ms frame budget).
    if let Some(ref_line) = reference
        && ref_line.value >= y_min
        && ref_line.value <= y_max
    {
        let ry = y_of(ref_line.value).round() as i32;
        let rc = Rgba::from(ref_line.colour);
        let dash = (5.0 * scale).round().max(2.0) as u32;
        let gap = (4.0 * scale).round().max(2.0) as u32;
        let period = dash + gap;
        if ry >= 0 && (ry as u32) < height {
            for x in (pad_left as u32)..((pad_left + plot_w) as u32).min(width) {
                if ((x - pad_left as u32) % period) < dash {
                    blend_pixel(&mut img, x, ry as u32, rc, 0.75);
                    if (ry as u32) + 1 < height {
                        blend_pixel(&mut img, x, (ry as u32) + 1, rc, 0.35);
                    }
                }
            }
        }
    }

    // 3. Draw series back-to-front (secondary first so primary sits crisp on top).
    let stroke_radius = 0.9 * scale;
    let bottom_y = pad_top + plot_h;
    for (idx, s) in series.iter().enumerate().rev() {
        if s.values.is_empty() {
            continue;
        }
        let colour = Rgba::from(s.colour);
        let n = s.values.len();
        let pts: Vec<(f32, f32)> = if n == 1 {
            let y = y_of(s.values[0]);
            vec![(pad_left, y), (pad_left + plot_w, y)]
        } else {
            s.values
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let x = pad_left + (i as f32 / (n - 1) as f32) * plot_w;
                    (x, y_of(v))
                })
                .collect()
        };

        // Soft vertical gradient area fill beneath the polyline.
        if s.fill_alpha > 0.001 {
            let x_start = (pts[0].0.floor() as i32).max(0) as u32;
            let x_end = (pts[pts.len() - 1].0.ceil() as i32).min(width as i32 - 1).max(0) as u32;
            let mut seg = 0usize;
            for x in x_start..=x_end {
                let xf = x as f32 + 0.5;
                while seg + 2 < pts.len() && pts[seg + 1].0 < xf {
                    seg += 1;
                }
                let (x0, y0) = pts[seg];
                let (x1, y1) = pts[seg + 1];
                let t = if (x1 - x0).abs() < 1e-4 { 0.0 } else { ((xf - x0) / (x1 - x0)).clamp(0.0, 1.0) };
                let curve_y = y0 + (y1 - y0) * t;
                let y_top = (curve_y.floor() as i32).max(0) as u32;
                let y_bot = (bottom_y.ceil() as i32).min(height as i32 - 1).max(0) as u32;
                let denom = (bottom_y - curve_y).max(1.0);
                for y in y_top..=y_bot {
                    let yf = y as f32 + 0.5;
                    let edge = (yf - curve_y + 0.5).clamp(0.0, 1.0);
                    let fade = (1.0 - ((yf - curve_y).max(0.0) / denom)).clamp(0.0, 1.0);
                    let alpha = s.fill_alpha * edge * fade.powf(1.25);
                    if alpha > 0.002 {
                        blend_pixel(&mut img, x, y, colour, alpha);
                    }
                }
            }
        }

        // Anti-aliased line stroke across each segment.
        for pair in pts.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            let margin = stroke_radius + 1.5;
            let min_x = (x0.min(x1) - margin).floor().max(0.0) as u32;
            let max_x = (x0.max(x1) + margin).ceil().min((width - 1) as f32) as u32;
            let min_y = (y0.min(y1) - margin).floor().max(0.0) as u32;
            let max_y = (y0.max(y1) + margin).ceil().min((height - 1) as f32) as u32;
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    let d = dist_to_segment(x as f32 + 0.5, y as f32 + 0.5, x0, y0, x1, y1);
                    let cov = (stroke_radius + 0.65 - d).clamp(0.0, 1.0);
                    if cov > 0.002 {
                        blend_pixel(&mut img, x, y, colour, cov);
                    }
                }
            }
        }

        // Crisp live endpoint dot on the primary series (index 0).
        if idx == 0
            && let Some(&(ex, ey)) = pts.last()
        {
            draw_dot(&mut img, ex, ey, 4.5 * scale, colour, 0.22);
            draw_dot(&mut img, ex, ey, 2.2 * scale, colour, 1.0);
        }
    }

    img
}

fn draw_dot(img: &mut image::RgbaImage, cx: f32, cy: f32, radius: f32, colour: Rgba, opacity: f32) {
    let (w, h) = img.dimensions();
    let min_x = (cx - radius - 1.5).floor().max(0.0) as u32;
    let max_x = (cx + radius + 1.5).ceil().min((w - 1) as f32) as u32;
    let min_y = (cy - radius - 1.5).floor().max(0.0) as u32;
    let max_y = (cy + radius + 1.5).ceil().min((h - 1) as f32) as u32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
            let cov = (radius + 0.5 - d).clamp(0.0, 1.0) * opacity;
            if cov > 0.002 {
                blend_pixel(img, x, y, colour, cov);
            }
        }
    }
}

fn dist_to_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len_sq = dx * dx + dy * dy;
    if len_sq < 1e-6 {
        return (px - x0).hypot(py - y0);
    }
    let t = (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = x0 + t * dx;
    let proj_y = y0 + t * dy;
    (px - proj_x).hypot(py - proj_y)
}

/// Straight-alpha Porter-Duff `source-over` into a BGRA pixel (GPUI's `RenderImage` layout).
fn blend_pixel(img: &mut image::RgbaImage, x: u32, y: u32, src: Rgba, coverage: f32) {
    let sa = (src.a * coverage).clamp(0.0, 1.0);
    if sa <= 0.001 {
        return;
    }
    let dst = img.get_pixel_mut(x, y);
    let [db, dg, dr, da_u8] = dst.0;
    let da = da_u8 as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0001 {
        return;
    }
    let mix = |sc: f32, dc_u8: u8| -> u8 {
        let dc = dc_u8 as f32 / 255.0;
        let out = (sc * sa + dc * da * (1.0 - sa)) / out_a;
        (out.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    dst.0 = [mix(src.b, db), mix(src.g, dg), mix(src.r, dr), (out_a.clamp(0.0, 1.0) * 255.0).round() as u8];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Appearance, Theme};

    #[test]
    fn nice_ceil_picks_clean_axis_steps() {
        assert_eq!(nice_ceil(12.0), 15.0);
        assert_eq!(nice_ceil(18.0), 20.0);
        assert_eq!(nice_ceil(424.0), 500.0);
        assert_eq!(nice_ceil(0.0), 1.0);
        let mb = 1024.0 * 1024.0;
        assert_eq!(nice_ceil_bytes(428.0 * mb), 500.0 * mb);
    }

    #[test]
    fn rasterizer_draws_visible_pixels_for_series_and_reference() {
        let theme = Theme::new(Appearance::Dark);
        let series = vec![
            Series { label: "Total", values: vec![100.0, 120.0, 150.0, 180.0], colour: theme.accent, fill_alpha: 0.24 },
            Series { label: "CEF", values: vec![40.0, 50.0, 65.0, 80.0], colour: theme.code_keyword, fill_alpha: 0.14 },
        ];
        let reference = Some(ReferenceLine { value: 160.0, label: "limit", colour: theme.warning });
        let img = rasterize(320, 120, 2.0, 0.0, 200.0, &series, reference, theme.border);
        let non_empty = img.pixels().filter(|p| p.0[3] > 0).count();
        assert!(non_empty > 200, "expected rasterized chart pixels, got {non_empty}");
    }
}
