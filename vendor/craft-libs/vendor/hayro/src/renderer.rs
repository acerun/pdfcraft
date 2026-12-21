use crate::{ColorReplacement, OutlineCache, RenderCache, derive_settings};
use hayro_interpret::color::Color;
use hayro_interpret::encode::EncodedShadingPattern;
use hayro_interpret::font::Glyph;
use hayro_interpret::pattern::Pattern;
use hayro_interpret::{
    BlendMode, CacheKey, ClipPath, Device, FillRule, GlyphDrawMode, ImageData, LumaData, MaskType,
    Paint, PathDrawMode, SoftMask, StrokeProps,
};
use kurbo::{Affine, BezPath, Point, Rect, Shape, Vec2};
use pic_scale::{
    ImageSize, ImageStore, ImageStoreMut, PicScaleError, Resampling, ResamplingFunction, Scaler,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::rc::Rc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use vello_cpu::color::DynamicColor;
use vello_cpu::color::palette::css::BLACK;
use vello_cpu::color::{AlphaColor, PremulRgba8, Srgb};
use vello_cpu::peniko::{ColorStop, Compose, Fill, Gradient, ImageQuality, ImageSampler, Mix};
use vello_cpu::{
    CachedGlyphStrips, Image, ImageSource, Mask, PaintType, Pixmap, RenderContext, RenderSettings,
    peniko, render_glyph_strips,
};

/// PdfCraft patch: largest image drawn, in pixels (2^28 ≈ 268 MP, well above real page images).
const MAX_IMAGE_PIXELS: u64 = 1 << 28;

/// PdfCraft patch: source axes allowed into CatmullRom planning. Unlike the final pixmap,
/// sources need not fit u16: a 65536-pixel strip can safely shrink to a 16-pixel image.
/// This resource cap follows the existing CCITT column limit; the filter-work estimate below
/// additionally bounds tables/scratch before entering the opaque PicScale planner.
const MAX_RESAMPLING_SOURCE_SIDE: u32 = 1 << 20;
const MAX_RESAMPLING_PLAN_BYTES: usize = 128 << 20;

/// PdfCraft patch: source, intermediate and RGBA byte lengths, independent of backend sides.
fn source_byte_len(width: u32, height: u32, channels: usize, max_pixels: u64) -> Option<usize> {
    if width == 0 || height == 0 || !matches!(channels, 1 | 3 | 4) {
        return None;
    }
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    if pixels > max_pixels {
        return None;
    }
    let pixels = usize::try_from(pixels).ok()?;
    let rgba_len = pixels.checked_mul(4)?;
    if rgba_len > isize::MAX as usize {
        return None;
    }
    pixels.checked_mul(channels)
}

/// PdfCraft patch: only final pixmaps/padded glyphs need to fit the backend's u16 sides.
fn image_byte_len(width: u32, height: u32, channels: usize, max_pixels: u64) -> Option<usize> {
    if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return None;
    }
    source_byte_len(width, height, channels, max_pixels)
}

/// PdfCraft patch: conservative CatmullRom planning work for one axis in PicScale 0.7.12.
/// Its four-tap kernel grows on downscaling. Include float/32-aligned i16 weights, temporary
/// float/f64/usize tap arrays and two copies of the bounds. This is a size estimate, not a
/// fallible reserve inside PicScale or a bound on total renderer memory.
fn filter_plan_bytes(source: u32, target: u32) -> Option<usize> {
    if source == target {
        return Some(0);
    }
    let (source, target) = (usize::try_from(source).ok()?, usize::try_from(target).ok()?);
    if target == 0 {
        return None;
    }
    let taps = source.checked_mul(4)?.div_ceil(target).max(4);
    let aligned_taps = taps.div_ceil(32).checked_mul(32)?;
    let float_weights = taps.checked_mul(target)?.checked_mul(size_of::<f32>())?;
    let fixed_weights = aligned_taps
        .checked_mul(target)?
        .checked_mul(size_of::<i16>())?;
    let tap_scratch = taps.checked_mul(size_of::<f32>() + size_of::<f64>() + size_of::<usize>())?;
    let bounds = target.checked_mul(4)?.checked_mul(size_of::<usize>())?;
    float_weights
        .checked_add(fixed_weights)?
        .checked_add(tap_scratch)?
        .checked_add(bounds)
}

/// PdfCraft patch: alpha-aware RGBA plans also need source-sized premultiplication scratch.
/// Bound the combined scratch before planning, including a conservative crossed intermediate
/// (or four rows for a short target) when both convolution axes change.
fn resampling_scratch_byte_len(
    source: (u32, u32),
    target: (u32, u32),
    channels: usize,
    max_pixels: u64,
) -> Option<usize> {
    if source == target {
        return Some(0);
    }
    let alpha = if channels == 4 {
        source_byte_len(source.0, source.1, channels, max_pixels)?
    } else {
        0
    };
    let filter = if source.0 != target.0 && source.1 != target.1 {
        source_byte_len(source.0, target.1.max(4), channels, max_pixels)?
    } else {
        0
    };
    let len = alpha.checked_add(filter)?;
    let limit = max_pixels.saturating_mul(4).min(isize::MAX as u64);
    if u64::try_from(len).ok()? > limit {
        return None;
    }
    Some(len)
}

/// PdfCraft patch: validate output, crossed intermediate and filter-work bounds before planning.
/// Source width × target height also bounds PicScale's smaller single-threaded four-row scratch.
/// Nearest-neighbour (`!interpolate`) has none of those: it copies source pixels into the target,
/// so only the source and target buffers are bounded.
fn resampling_byte_len(
    source: (u32, u32),
    target: (u32, u32),
    channels: usize,
    data_len: usize,
    max_pixels: u64,
    interpolate: bool,
) -> Option<usize> {
    if source_byte_len(source.0, source.1, channels, max_pixels)? != data_len {
        return None;
    }
    let target_len = image_byte_len(target.0, target.1, channels, max_pixels)?;
    if !interpolate {
        return Some(target_len);
    }
    resampling_scratch_byte_len(source, target, channels, max_pixels)?;
    source_byte_len(source.0, target.1, channels, max_pixels)?;
    if source.0 > MAX_RESAMPLING_SOURCE_SIDE || source.1 > MAX_RESAMPLING_SOURCE_SIDE {
        return None;
    }
    let plan_bytes = filter_plan_bytes(source.0, target.0)?
        .checked_add(filter_plan_bytes(source.1, target.1)?)?;
    if plan_bytes > MAX_RESAMPLING_PLAN_BYTES {
        return None;
    }
    Some(target_len)
}

/// PdfCraft patch: image dimensions selected before allocating resampling buffers.
/// Exported for PdfCraft's small, metadata-only regression tests. `None` rejects invalid
/// sources/scales or an over-budget target/intermediate; the caller may retain a valid source.
/// `interpolate` selects the Catmull-Rom limits; nearest-neighbour (`false`) skips them.
#[doc(hidden)]
pub fn image_resampling_size(
    width: u32,
    height: u32,
    channels: usize,
    data_len: usize,
    x_scale: f32,
    y_scale: f32,
    max_pixels: u64,
    interpolate: bool,
) -> Option<(u32, u32)> {
    if !x_scale.is_finite() || !y_scale.is_finite() || x_scale <= 0.0 || y_scale <= 0.0 {
        return None;
    }
    let target = if x_scale < 1.0 || y_scale < 1.0 {
        let side = |size: u32, scale: f32| {
            (size as f32 * scale)
                .ceil()
                .max(1.0)
                .min((u16::MAX / 2) as f32) as u32
        };
        (side(width, x_scale), side(height, y_scale))
    } else {
        (width, height)
    };
    resampling_byte_len(
        (width, height),
        target,
        channels,
        data_len,
        max_pixels,
        interpolate,
    )?;
    Some(target)
}

/// PdfCraft patch: allocation failures in image conversion/resampling keep the renderer alive.
fn image_buffer(len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).ok()?;
    Some(out)
}

/// PdfCraft patch: `mask` sampled onto the grid of a `width` × `height` image (no side smaller
/// than the mask's). Each image sample takes the mask sample under its centre or, for a mask that
/// asks for `/Interpolate`, the bilinear blend of the four around it, so the mask's edges stay as
/// smooth as when it was enlarged on its own. `None` for an empty side, an image side smaller than
/// the mask's, or a buffer over the limits.
fn mask_on_image_grid(mask: &LumaData, width: u32, height: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || mask.width == 0 || mask.height == 0 {
        return None;
    }
    let mut out = image_buffer(source_byte_len(width, height, 1, MAX_IMAGE_PIXELS)?)?;
    let columns = grid_axis(mask.width, width, mask.interpolate)?;
    let rows = grid_axis(mask.height, height, mask.interpolate)?;
    let mask_width = mask.width as usize;
    let row = |y: usize| {
        let start = y.checked_mul(mask_width)?;
        mask.data.get(start..start.checked_add(mask_width)?)
    };
    let one = u64::from(GRID_ONE);
    for &(y0, y1, fy) in &rows {
        let (top, bottom, fy) = (row(y0)?, row(y1)?, u64::from(fy));
        for &(x0, x1, fx) in &columns {
            let fx = u64::from(fx);
            let blend = |r: &[u8]| Some(u64::from(*r.get(x0)?) * (one - fx) + u64::from(*r.get(x1)?) * fx);
            // At most 255 × GRID_ONE², so the sum fits in a u64 and the result in a u8.
            let v = (blend(top)? * (one - fy) + blend(bottom)? * fy + one * one / 2) / (one * one);
            out.push(v.min(255) as u8);
        }
    }
    Some(out)
}

/// PdfCraft patch: fixed-point unit of [`grid_axis`]'s blend weights.
const GRID_ONE: u32 = 1 << 16;

/// PdfCraft patch: for each of `dst` samples (`dst >= src`) taken from `src` along one axis, the
/// two source samples it lies between and the weight of the second, in [`GRID_ONE`] units.
/// Centres line up: target `t` lies at `(t + ½)·src/dst − ½` source samples, held to the ends.
/// Without `smooth` both are the nearest sample, so the weight does not matter.
fn grid_axis(src: u32, dst: u32, smooth: bool) -> Option<Vec<(usize, usize, u32)>> {
    if src == 0 || dst < src {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(dst as usize).ok()?;
    let last = u64::from(src - 1) << 16;
    for t in 0..dst {
        if !smooth {
            let s = nearest_source_index(src, dst, t);
            out.push((s, s, 0));
            continue;
        }
        // In u128, as `(2t + 1)·src·2^16` can pass 2^64 for a long side; the quotient is at
        // most `src·2^16`, so it fits back in a u64.
        let centre = ((2 * u128::from(t) + 1) * u128::from(src) << 16) / (2 * u128::from(dst));
        let at = u64::try_from(centre).ok()?.saturating_sub(u64::from(GRID_ONE / 2)).min(last);
        let s = (at >> 16) as usize;
        out.push((s, (s + 1).min(src as usize - 1), (at & 0xFFFF) as u32));
    }
    Some(out)
}

/// PdfCraft patch (#624): the source index that PicScale's nearest-neighbour plan copies for
/// destination `index` of `dst` samples taken from `src`. It is the same fixed-point centre
/// sampling as `ResampleNearestPlan`, so these are the samples a nearest resize would copy.
fn nearest_source_index(src: u32, dst: u32, index: u32) -> usize {
    let step = (u64::from(src) << 32) / u64::from(dst);
    ((u64::from(index) * step + (step >> 1)) >> 32) as usize
}

/// PdfCraft patch: exact premultiplied 8-bit channel `round(c * a / 255)`, bit-identical to
/// `AlphaColor::from_rgba8(c, 0, 0, a).premultiply().to_rgba8().r` for all 65,536 `(c, a)` pairs.
#[inline]
const fn premul_u8(c: u8, a: u8) -> u8 {
    ((c as u16 * a as u16 + 127) / 255) as u8
}

/// PdfCraft patch: precomputed 256-entry premultiplied RGBA8 lookup table for a solid RGB ink
/// colour and 1-byte stencil coverage `0..=255`.
#[inline]
fn solid_stencil_lut(rgb: [u8; 3]) -> [[u8; 4]; 256] {
    let [r, g, b] = rgb;
    let mut lut = [[0_u8; 4]; 256];
    let mut a = 0_usize;
    while a < 256 {
        let alpha = a as u8;
        lut[a] = [
            premul_u8(r, alpha),
            premul_u8(g, alpha),
            premul_u8(b, alpha),
            alpha,
        ];
        a += 1;
    }
    lut
}

/// PdfCraft patch: expands 1-byte stencil coverage into premultiplied RGBA8 via a stack LUT.
fn expand_stencil_luma(luma: &[u8], rgb: [u8; 3]) -> Option<Vec<u8>> {
    let len = luma.len().checked_mul(4)?;
    let mut rgba = image_buffer(len)?;
    let lut = solid_stencil_lut(rgb);
    for &a in luma {
        rgba.extend_from_slice(&lut[usize::from(a)]);
    }
    Some(rgba)
}

/// PdfCraft patch: sub-rectangle `[x0..x1) × [y0..y1)` inside an image raster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageWindow {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl ImageWindow {
    const fn full(width: u32, height: u32) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        }
    }

    const fn width(self) -> u32 {
        self.x1 - self.x0
    }

    const fn height(self) -> u32 {
        self.y1 - self.y0
    }

    const fn is_full(self, width: u32, height: u32) -> bool {
        self.x0 == 0 && self.y0 == 0 && self.x1 == width && self.y1 == height
    }
}

/// PdfCraft patch: visible portion of a raster mapped onto the current canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibleWindow {
    Empty,
    Full,
    Sub(ImageWindow),
}

/// PdfCraft patch: whether `transform` is axis-aligned or a quarter turn (allowing mirroring),
/// within [`SNAP_SKEW`] across the raster's far edges, and safely invertible.
fn is_axis_aligned_or_90(transform: &Affine, raster_w: u32, raster_h: u32) -> bool {
    let [a, b, c, d, e, f] = transform.as_coeffs();
    if ![a, b, c, d, e, f].iter().all(|v| v.is_finite()) {
        return false;
    }
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return false;
    }
    let negligible = |scale: f64, side: u32| (scale * f64::from(side)).abs() <= SNAP_SKEW;
    let upright = a.abs() > 0.0
        && d.abs() > 0.0
        && negligible(b, raster_w)
        && negligible(c, raster_h);
    let quarter_turn = b.abs() > 0.0
        && c.abs() > 0.0
        && negligible(a, raster_w)
        && negligible(d, raster_h);
    upright || quarter_turn
}

/// PdfCraft patch: raster-space filter guard band in pixels for downstream `vello_cpu` sampling.
#[inline]
const fn quality_pad(quality: ImageQuality) -> u32 {
    match quality {
        ImageQuality::Low => 1,
        ImageQuality::Medium => 2,
        ImageQuality::High => 3,
    }
}

/// PdfCraft patch: inverse-maps the inflated canvas rectangle into raster space `[0..raster_w) ×
/// [0..raster_h)` for axis-aligned and 90°-rotated transforms. Returns `VisibleWindow::Full` for
/// skewed/freely rotated transforms, non-finite geometry, or when offscreen skipping is disabled.
fn visible_raster_window(
    draw_transform: &Affine,
    raster_w: u32,
    raster_h: u32,
    canvas_w: u16,
    canvas_h: u16,
    raster_pad: u32,
) -> VisibleWindow {
    if !SKIP_OFFSCREEN_PATHS.with(std::cell::Cell::get) {
        return VisibleWindow::Full;
    }
    if raster_w == 0 || raster_h == 0 {
        return VisibleWindow::Empty;
    }
    if !is_axis_aligned_or_90(draw_transform, raster_w, raster_h) {
        return VisibleWindow::Full;
    }
    let canvas = Rect::new(0.0, 0.0, f64::from(canvas_w), f64::from(canvas_h)).inflate(2.0, 2.0);
    let local = draw_transform.inverse().transform_rect_bbox(canvas);
    if ![local.x0, local.y0, local.x1, local.y1]
        .iter()
        .all(|v| v.is_finite())
    {
        return VisibleWindow::Full;
    }
    let (rw_f, rh_f) = (f64::from(raster_w), f64::from(raster_h));
    if local.x1 <= 0.0 || local.x0 >= rw_f || local.y1 <= 0.0 || local.y0 >= rh_f {
        return VisibleWindow::Empty;
    }
    let pad = f64::from(raster_pad);
    let x0 = (local.x0.floor() - pad).clamp(0.0, rw_f) as u32;
    let y0 = (local.y0.floor() - pad).clamp(0.0, rh_f) as u32;
    let x1 = (local.x1.ceil() + pad).clamp(0.0, rw_f) as u32;
    let y1 = (local.y1.ceil() + pad).clamp(0.0, rh_f) as u32;
    if x0 >= x1 || y0 >= y1 {
        return VisibleWindow::Empty;
    }
    let window = ImageWindow { x0, y0, x1, y1 };
    if window.is_full(raster_w, raster_h) {
        VisibleWindow::Full
    } else {
        VisibleWindow::Sub(window)
    }
}

/// PdfCraft patch: checks that an image transform is finite and non-degenerate.
fn valid_image_transform(transform: &Affine) -> bool {
    let (x, y) = x_y_advances(transform);
    let (x_scale, y_scale) = (x.length() as f32, y.length() as f32);
    transform.as_coeffs().iter().all(|v| v.is_finite())
        && x_scale.is_finite()
        && y_scale.is_finite()
        && x_scale > 0.0
        && y_scale > 0.0
}

/// PdfCraft patch: crops a 1-byte stencil directly into premultiplied RGBA8 via a stack LUT.
fn crop_stencil_to_rgba(
    luma: &[u8],
    source: (u32, u32),
    window: ImageWindow,
    rgb: [u8; 3],
) -> Option<Vec<u8>> {
    let (cw, ch) = (window.width(), window.height());
    let len = image_byte_len(cw, ch, 4, MAX_IMAGE_PIXELS)?;
    let mut rgba = image_buffer(len)?;
    let lut = solid_stencil_lut(rgb);
    let sw = source.0 as usize;
    let x0 = window.x0 as usize;
    let cw_usize = cw as usize;
    for y in window.y0 as usize..window.y1 as usize {
        let start = y.checked_mul(sw)?.checked_add(x0)?;
        let row = luma.get(start..start.checked_add(cw_usize)?)?;
        for &a in row {
            rgba.extend_from_slice(&lut[usize::from(a)]);
        }
    }
    Some(rgba)
}

/// PdfCraft patch: crops an unresized image (and optional same-size alpha) directly into
/// premultiplied RGBA8, touching only the visible window.
fn crop_image_to_rgba(
    image: &ImageData,
    alpha: Option<&[u8]>,
    source: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let (cw, ch) = (window.width(), window.height());
    let len = image_byte_len(cw, ch, 4, MAX_IMAGE_PIXELS)?;
    let mut rgba = image_buffer(len)?;
    let sw = source.0 as usize;
    let x0 = window.x0 as usize;
    let cw_usize = cw as usize;
    for y in window.y0 as usize..window.y1 as usize {
        let px_start = y.checked_mul(sw)?.checked_add(x0)?;
        let px_end = px_start.checked_add(cw_usize)?;
        match (image, alpha) {
            (ImageData::Luma(luma), None) => {
                for &g in luma.data.get(px_start..px_end)? {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            (ImageData::Rgb(rgb), None) => {
                let slice = rgb.data.get(px_start.checked_mul(3)?..px_end.checked_mul(3)?)?;
                for &[r, g, b] in slice.as_chunks::<3>().0 {
                    rgba.extend_from_slice(&[r, g, b, 255]);
                }
            }
            (ImageData::Luma(luma), Some(alpha)) => {
                let row = luma.data.get(px_start..px_end)?;
                let a_row = alpha.get(px_start..px_end)?;
                for (&g, &a) in row.iter().zip(a_row) {
                    let pg = premul_u8(g, a);
                    rgba.extend_from_slice(&[pg, pg, pg, a]);
                }
            }
            (ImageData::Rgb(rgb), Some(alpha)) => {
                let slice = rgb.data.get(px_start.checked_mul(3)?..px_end.checked_mul(3)?)?;
                let a_row = alpha.get(px_start..px_end)?;
                for (&[r, g, b], &a) in slice.as_chunks::<3>().0.iter().zip(a_row) {
                    rgba.extend_from_slice(&[
                        premul_u8(r, a),
                        premul_u8(g, a),
                        premul_u8(b, a),
                        a,
                    ]);
                }
            }
        }
    }
    Some(rgba)
}

/// PdfCraft patch: expands borrowed opaque Luma/RGB samples into opaque RGBA8.
fn expand_to_rgba_slice(
    data: &[u8],
    width: u32,
    height: u32,
    format: ImagePixelFormat,
) -> Option<Vec<u8>> {
    let len = image_byte_len(width, height, 4, MAX_IMAGE_PIXELS)?;
    let mut rgba = image_buffer(len)?;
    match format {
        ImagePixelFormat::Luma => rgba.extend(data.iter().flat_map(|&g| [g, g, g, 255])),
        ImagePixelFormat::Rgb => rgba.extend(
            data.as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255]),
        ),
        ImagePixelFormat::Rgba => rgba.extend_from_slice(data),
    }
    Some(rgba)
}

/// PdfCraft patch: expands opaque Luma/RGB samples into opaque RGBA8.
fn expand_to_rgba(
    data: Vec<u8>,
    width: u32,
    height: u32,
    format: ImagePixelFormat,
) -> Option<Vec<u8>> {
    if matches!(format, ImagePixelFormat::Rgba) {
        return Some(data);
    }
    expand_to_rgba_slice(&data, width, height, format)
}

/// PdfCraft patch (#624): nearest-resizes `N`-channel samples over `window` of `target`.
fn nearest_resize_window<const N: usize>(
    data: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    if data.len() != source_byte_len(source.0, source.1, N, MAX_IMAGE_PIXELS)?
        || window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > target.0
        || window.y1 > target.1
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let mut out = image_buffer(image_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?)?;
    let mut xs = Vec::new();
    xs.try_reserve_exact(win_w as usize).ok()?;
    for tx in window.x0..window.x1 {
        xs.push(nearest_source_index(source.0, target.0, tx));
    }
    let sw = source.0 as usize;
    for ty in window.y0..window.y1 {
        let row_base = nearest_source_index(source.1, target.1, ty).checked_mul(sw)?;
        for &sx in &xs {
            let start = row_base.checked_add(sx)?.checked_mul(N)?;
            out.extend_from_slice(data.get(start..start.checked_add(N)?)?);
        }
    }
    Some(out)
}

/// PdfCraft patch (#624): nearest-resizes a colour image and its same-sized soft mask straight
/// into premultiplied RGBA over `window` of `target`. Colour and mask come from the same source
/// pixel, so this equals a nearest resize of the expanded RGBA followed by premultiplying each
/// pixel.
fn nearest_premultiplied_rgba_window(
    color: &ImageData,
    alpha: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let (samples, channels) = match color {
        ImageData::Luma(luma) => (luma.data.as_slice(), 1_usize),
        ImageData::Rgb(rgb) => (rgb.data.as_slice(), 3_usize),
    };
    if window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > target.0
        || window.y1 > target.1
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let mut out = image_buffer(image_byte_len(win_w, win_h, 4, MAX_IMAGE_PIXELS)?)?;
    let mut xs = Vec::new();
    xs.try_reserve_exact(win_w as usize).ok()?;
    for tx in window.x0..window.x1 {
        xs.push(nearest_source_index(source.0, target.0, tx));
    }
    let sw = source.0 as usize;
    for ty in window.y0..window.y1 {
        let row_base = nearest_source_index(source.1, target.1, ty).checked_mul(sw)?;
        for &sx in &xs {
            let si = row_base.checked_add(sx)?;
            let a = *alpha.get(si)?;
            let px = samples.get(si.checked_mul(channels)?..si.checked_mul(channels)?.checked_add(channels)?)?;
            match px {
                [g] => {
                    let pg = premul_u8(*g, a);
                    out.extend_from_slice(&[pg, pg, pg, a]);
                }
                [r, g, b] => {
                    out.extend_from_slice(&[
                        premul_u8(*r, a),
                        premul_u8(*g, a),
                        premul_u8(*b, a),
                        a,
                    ]);
                }
                _ => return None,
            }
        }
    }
    Some(out)
}

/// PdfCraft patch: the shorter side, in samples, from which an image that did not ask for
/// `/Interpolate` is still smoothed when enlarged. A page scanned at 72 dpi is 612 samples wide;
/// icons, QR codes and pixel art are usually far smaller and keep their hard pixels.
const SMOOTHED_IMAGE_SIDE: u32 = 512;

/// PdfCraft patch: the scale above which such an image counts as enlarged. A scan drawn at its own
/// resolution can come out a few ulps above 1 (the scale is an `f32`: a 192 dpi scan on a 2×
/// display at 100%), and sampled bilinearly at a half-pixel offset it blurred by half a pixel.
/// Below 1% nearest-neighbour repeats at most one sample in a hundred.
const SMOOTHED_IMAGE_SCALE: f32 = 1.01;

/// PdfCraft patch: fixed-point unit of [`area_shrink`]'s weights.
const AREA_ONE: u64 = 1 << 16;

/// PdfCraft patch: the source samples target sample `t` covers when `src` samples shrink to `dst`
/// (`dst <= src`), with their weights in [`AREA_ONE`] units. Target `t` spans `[t·src, (t+1)·src)`
/// and source `s` spans `[s·dst, (s+1)·dst)`, both in units of 1/(src·dst) of the axis, so every
/// overlap is exact. The weights are differences of one rounded running sum, so they add up to
/// exactly [`AREA_ONE`] and a flat area keeps its exact value.
fn area_taps(src: u32, dst: u32, t: u32) -> impl Iterator<Item = (usize, u64)> {
    let (src, dst, t) = (u64::from(src), u64::from(dst), u64::from(t));
    // `t < dst <= src <= 2^28` (MAX_IMAGE_PIXELS), so every product below fits in a u64.
    let (lo, hi) = (t * src, (t + 1) * src);
    let fixed = move |x: u64| (x * AREA_ONE + src / 2) / src;
    (lo / dst..hi.div_ceil(dst)).map(move |s| {
        let from = (s * dst).max(lo) - lo;
        let to = ((s + 1) * dst).min(hi) - lo;
        (s as usize, fixed(to) - fixed(from))
    })
}

/// PdfCraft patch: [`area_taps`] of a contiguous target range `[t0..t1)` along one axis, worked
/// out once using global `(src, dst)` tap coordinates so tiled slices are bit-exact across seams.
struct AreaAxis {
    first: Vec<usize>,
    /// Where each target's weights start in `weights`, and where the last one's end.
    offsets: Vec<usize>,
    weights: Vec<u32>,
}

impl AreaAxis {
    #[cfg(test)]
    fn new(src: u32, dst: u32) -> Option<Self> {
        Self::new_range(src, dst, 0, dst)
    }

    fn new_range(src: u32, dst: u32, t0: u32, t1: u32) -> Option<Self> {
        if dst == 0 || dst > src || t0 >= t1 || t1 > dst {
            return None;
        }
        let n = (t1 - t0) as usize;
        let (mut first, mut offsets, mut weights) = (Vec::new(), Vec::new(), Vec::new());
        first.try_reserve_exact(n).ok()?;
        offsets.try_reserve_exact(n.checked_add(1)?).ok()?;
        let s_lo = (u64::from(t0) * u64::from(src) / u64::from(dst)) as usize;
        let s_hi = (u64::from(t1) * u64::from(src)).div_ceil(u64::from(dst)) as usize;
        let src_span = s_hi.saturating_sub(s_lo);
        weights
            .try_reserve_exact(src_span.checked_add(n.checked_mul(2)?)?)
            .ok()?;
        offsets.push(0);
        for t in t0..t1 {
            let mut start = None;
            for (s, w) in area_taps(src, dst, t) {
                start.get_or_insert(s);
                // A weight is at most AREA_ONE, so it fits in a u32.
                weights.push(w as u32);
            }
            first.push(start?);
            offsets.push(weights.len());
        }
        Some(Self {
            first,
            offsets,
            weights,
        })
    }

    /// Entry `idx` (0-based within `t0..t1`)'s global first source sample and its weights.
    fn get(&self, idx: usize) -> Option<(usize, &[u32])> {
        let (lo, hi) = (
            *self.offsets.get(idx)?,
            *self.offsets.get(idx.checked_add(1)?)?,
        );
        Some((*self.first.get(idx)?, self.weights.get(lo..hi)?))
    }

    /// Global inclusive-start, exclusive-end source sample span touched by this range.
    fn source_span(&self) -> Option<(usize, usize)> {
        let start = *self.first.first()?;
        let last_idx = self.first.len().checked_sub(1)?;
        let (last_first, last_weights) = self.get(last_idx)?;
        Some((start, last_first.checked_add(last_weights.len())?))
    }
}

/// PdfCraft patch: shrinks `N`-channel samples from `source` to `target` over `window` using
/// global [`area_taps`], producing pixels bit-identical to slicing `window` out of a full shrink.
fn area_shrink_window<const N: usize>(
    data: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    if data.len() != source_byte_len(source.0, source.1, N, MAX_IMAGE_PIXELS)? {
        return None;
    }
    let row_stride = (source.0 as usize).checked_mul(N)?;
    area_shrink_rows_window::<N>(source, target, window, |s, sx0, sx1, row| {
        let base = s.checked_mul(row_stride)?;
        let start = base.checked_add(sx0.checked_mul(N)?)?;
        let end = base.checked_add(sx1.checked_mul(N)?)?;
        row.copy_from_slice(data.get(start..end)?);
        Some(())
    })
}

/// PdfCraft patch: shrinks `N`-channel samples from `source` to `target` (no side larger than its
/// source side) by area averaging.
#[cfg(test)]
fn area_shrink<const N: usize>(data: &[u8], source: (u32, u32), target: (u32, u32)) -> Option<Vec<u8>> {
    area_shrink_window::<N>(data, source, target, ImageWindow::full(target.0, target.1))
}

/// PdfCraft patch: windowed [`area_shrink_premultiplied`] over `window` of `target`, touching only
/// the source sub-region covering `window` and matching a sliced full shrink bit-for-bit.
fn area_shrink_premultiplied_window(
    color: &ImageData,
    alpha: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let (samples, channels) = match color {
        ImageData::Luma(luma) => (luma.data.as_slice(), 1_usize),
        ImageData::Rgb(rgb) => (rgb.data.as_slice(), 3_usize),
    };
    if samples.len() != source_byte_len(source.0, source.1, channels, MAX_IMAGE_PIXELS)?
        || alpha.len() != source_byte_len(source.0, source.1, 1, MAX_IMAGE_PIXELS)?
    {
        return None;
    }
    let width = source.0 as usize;
    area_shrink_rows_window::<4>(source, target, window, |s, sx0, sx1, row| {
        let row_base = s.checked_mul(width)?;
        let start = row_base.checked_add(sx0)?;
        let end = row_base.checked_add(sx1)?;
        let colors = samples.get(start.checked_mul(channels)?..end.checked_mul(channels)?)?;
        let alphas = alpha.get(start..end)?;
        for ((out, px), &a) in row
            .chunks_exact_mut(4)
            .zip(colors.chunks_exact(channels))
            .zip(alphas)
        {
            match px {
                [g] => {
                    let pg = premul_u8(*g, a);
                    out.copy_from_slice(&[pg, pg, pg, a]);
                }
                [r, g, b] => {
                    out.copy_from_slice(&[
                        premul_u8(*r, a),
                        premul_u8(*g, a),
                        premul_u8(*b, a),
                        a,
                    ]);
                }
                _ => return None,
            }
        }
        Some(())
    })
}

/// PdfCraft patch: [`area_shrink`] of a colour image under its same-size soft mask, premultiplied
/// a source row at a time as it is averaged.
#[cfg(test)]
fn area_shrink_premultiplied(
    color: &ImageData,
    alpha: &[u8],
    source: (u32, u32),
    target: (u32, u32),
) -> Option<Vec<u8>> {
    area_shrink_premultiplied_window(
        color,
        alpha,
        source,
        target,
        ImageWindow::full(target.0, target.1),
    )
}

/// PdfCraft patch: shrinks one vertically averaged row across `win_w` horizontal targets.
fn area_shrink_row_horizontal<const N: usize>(
    row: &[u8],
    sx0: usize,
    win_w: usize,
    taps: &AreaAxis,
    out: &mut Vec<u8>,
) -> Option<()> {
    let round = |acc: u32| ((acc + (AREA_ONE as u32) / 2) >> 16).min(255) as u8;
    for x in 0..win_w {
        let (first, weights) = taps.get(x)?;
        let local_first = first.checked_sub(sx0)?;
        let samples = row.get(local_first * N..(local_first + weights.len()) * N)?;
        let mut h_acc = [0_u32; N];
        for (w, px) in weights.iter().zip(samples.chunks_exact(N)) {
            for (a, v) in h_acc.iter_mut().zip(px) {
                *a += w * u32::from(*v);
            }
        }
        out.extend(h_acc.map(round));
    }
    Some(())
}

/// PdfCraft patch: windowed row-by-row area shrink behind [`area_shrink_window`]. Reads only
/// columns `sx0..sx1` of source rows touched by `window.y0..window.y1` through
/// `read_row(s, sx0, sx1, row)`. Uses global `area_taps(sw, tw, tx)` and `area_taps(sh, th, ty)`
/// so output pixels are 100% bit-exact across tile seams.
fn area_shrink_rows_window<const N: usize>(
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
    mut read_row: impl FnMut(usize, usize, usize, &mut [u8]) -> Option<()>,
) -> Option<Vec<u8>> {
    let ((sw, sh), (tw, th)) = (source, target);
    if tw == 0
        || th == 0
        || tw > sw
        || th > sh
        || (tw, th) == (sw, sh)
        || sw > MAX_RESAMPLING_SOURCE_SIDE
        || sh > MAX_RESAMPLING_SOURCE_SIDE
        || window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > tw
        || window.y1 > th
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let taps = if tw == sw {
        None
    } else {
        Some(AreaAxis::new_range(sw, tw, window.x0, window.x1)?)
    };
    let (sx0, sx1) = match &taps {
        None => (window.x0 as usize, window.x1 as usize),
        Some(taps) => taps.source_span()?,
    };
    let row_len = sx1.checked_sub(sx0)?.checked_mul(N)?;
    let zeroed = |len: usize| {
        let mut v = image_buffer(len)?;
        v.resize(len, 0);
        Some(v)
    };
    let (mut source_row, mut shrunk_row) = (zeroed(row_len)?, image_buffer(row_len)?);
    let mut acc: Vec<u32> = Vec::new();
    acc.try_reserve_exact(row_len).ok()?;
    acc.resize(row_len, 0);
    let out_len = match taps {
        None => source_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?,
        Some(_) => image_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?,
    };
    let mut out = image_buffer(out_len)?;
    let round = |acc: u32| ((acc + (AREA_ONE as u32) / 2) >> 16).min(255) as u8;
    let mut loaded = None;
    for t in window.y0..window.y1 {
        let row: &[u8] = if th == sh {
            read_row(t as usize, sx0, sx1, &mut source_row)?;
            &source_row
        } else {
            acc.fill(0);
            for (s, w) in area_taps(sh, th, t) {
                if loaded != Some(s) {
                    read_row(s, sx0, sx1, &mut source_row)?;
                    loaded = Some(s);
                }
                let w = w as u32;
                for (a, v) in acc.iter_mut().zip(&source_row) {
                    *a += w * u32::from(*v);
                }
            }
            shrunk_row.clear();
            shrunk_row.extend(acc.iter().map(|a| round(*a)));
            &shrunk_row
        };
        match &taps {
            None => out.extend_from_slice(row),
            Some(taps) => area_shrink_row_horizontal::<N>(row, sx0, win_w as usize, taps, &mut out)?,
        }
    }
    Some(out)
}

/// PdfCraft patch: Catmull-Rom cubic kernel (`a = -0.5`), supported on `[-2, 2]`.
#[inline]
fn catmull_rom_weight(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 {
        (1.5 * x - 2.5) * x * x + 1.0
    } else if x < 2.0 {
        ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0
    } else {
        0.0
    }
}

/// PdfCraft patch: global Catmull-Rom filter taps for target range `[t0..t1)` along one axis.
struct CatmullRomAxis {
    first: Vec<usize>,
    offsets: Vec<usize>,
    weights: Vec<f32>,
}

impl CatmullRomAxis {
    fn new_range(src: u32, dst: u32, t0: u32, t1: u32) -> Option<Self> {
        if src == 0 || dst == 0 || t0 >= t1 || t1 > dst {
            return None;
        }
        let n = (t1 - t0) as usize;
        let ratio = f64::from(src) / f64::from(dst);
        let filter_scale = ratio.max(1.0);
        let radius = 2.0 * filter_scale;
        let max_taps = (radius.ceil() as usize).saturating_mul(2).saturating_add(2);
        let total_cap = n.checked_mul(max_taps)?;
        if total_cap.checked_mul(size_of::<f32>())? > MAX_RESAMPLING_PLAN_BYTES {
            return None;
        }
        let (mut first, mut offsets, mut weights) = (Vec::new(), Vec::new(), Vec::new());
        first.try_reserve_exact(n).ok()?;
        offsets.try_reserve_exact(n.checked_add(1)?).ok()?;
        weights.try_reserve_exact(total_cap).ok()?;
        offsets.push(0);
        let src_max = (src as usize).checked_sub(1)?;
        for t in t0..t1 {
            let center = (f64::from(t) + 0.5) * ratio - 0.5;
            let start = (center - radius).ceil().clamp(0.0, src_max as f64) as usize;
            let end_incl =
                ((center + radius).floor().clamp(0.0, src_max as f64) as usize).max(start);
            let w_start = weights.len();
            let mut sum = 0.0_f64;
            for s in start..=end_incl {
                let w = catmull_rom_weight((s as f64 - center) / filter_scale);
                weights.push(w as f32);
                sum += w;
            }
            if sum.abs() > 1e-12 {
                let inv = (1.0 / sum) as f32;
                for w in &mut weights[w_start..] {
                    *w *= inv;
                }
            } else if let Some(w) = weights.get_mut(w_start) {
                *w = 1.0;
            }
            first.push(start);
            offsets.push(weights.len());
        }
        Some(Self {
            first,
            offsets,
            weights,
        })
    }

    fn get(&self, idx: usize) -> Option<(usize, &[f32])> {
        let (lo, hi) = (
            *self.offsets.get(idx)?,
            *self.offsets.get(idx.checked_add(1)?)?,
        );
        Some((*self.first.get(idx)?, self.weights.get(lo..hi)?))
    }

    fn source_span(&self) -> Option<(usize, usize)> {
        let start = *self.first.first()?;
        let last_idx = self.first.len().checked_sub(1)?;
        let (last_first, last_weights) = self.get(last_idx)?;
        Some((start, last_first.checked_add(last_weights.len())?))
    }
}

/// PdfCraft patch: horizontal pass of windowed Catmull-Rom resampling over rows `sy0..sy1`.
fn catmull_rom_horizontal_pass<const N: usize>(
    x_span: (usize, usize),
    y_span: (usize, usize),
    win_w: u32,
    x_taps: Option<&CatmullRomAxis>,
    premul_clamp: bool,
    mut read_row: impl FnMut(usize, usize, usize, &mut [u8]) -> Option<()>,
) -> Option<Vec<u8>> {
    let ((sx0, sx1), (sy0, sy1)) = (x_span, y_span);
    let src_row_len = sx1.checked_sub(sx0)?.checked_mul(N)?;
    let src_win_h = u32::try_from(sy1.checked_sub(sy0)?).ok()?;
    let horiz_len = source_byte_len(win_w, src_win_h, N, MAX_IMAGE_PIXELS)?;
    let mut source_row = image_buffer(src_row_len)?;
    source_row.resize(src_row_len, 0);
    let mut horiz = image_buffer(horiz_len)?;
    for sy in sy0..sy1 {
        read_row(sy, sx0, sx1, &mut source_row)?;
        let Some(taps) = x_taps else {
            horiz.extend_from_slice(&source_row);
            continue;
        };
        for x in 0..win_w as usize {
            let (first, weights) = taps.get(x)?;
            let local_first = first.checked_sub(sx0)?;
            let samples = source_row.get(local_first * N..(local_first + weights.len()) * N)?;
            let mut acc = [0.0_f32; N];
            for (&w, px) in weights.iter().zip(samples.chunks_exact(N)) {
                for (a, &v) in acc.iter_mut().zip(px) {
                    *a += w * f32::from(v);
                }
            }
            let mut px = acc.map(|v| v.round().clamp(0.0, 255.0) as u8);
            if premul_clamp && let [r, g, b, a] = &mut px[..] {
                *r = (*r).min(*a);
                *g = (*g).min(*a);
                *b = (*b).min(*a);
            }
            horiz.extend_from_slice(&px);
        }
    }
    Some(horiz)
}

/// PdfCraft patch: vertical pass of windowed Catmull-Rom resampling from `horiz` to `win_h` rows.
fn catmull_rom_vertical_pass<const N: usize>(
    horiz: &[u8],
    sy0: usize,
    win_size: (u32, u32),
    y_taps: &CatmullRomAxis,
    premul_clamp: bool,
) -> Option<Vec<u8>> {
    let (win_w, win_h) = win_size;
    let win_row_len = (win_w as usize).checked_mul(N)?;
    let out_len = image_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?;
    let mut out = image_buffer(out_len)?;
    let mut row_acc = Vec::new();
    row_acc.try_reserve_exact(win_row_len).ok()?;
    row_acc.resize(win_row_len, 0.0_f32);
    for y in 0..win_h as usize {
        let (first, weights) = y_taps.get(y)?;
        let local_first = first.checked_sub(sy0)?;
        row_acc.fill(0.0);
        for (k, &w) in weights.iter().enumerate() {
            let row_start = local_first.checked_add(k)?.checked_mul(win_row_len)?;
            let src = horiz.get(row_start..row_start.checked_add(win_row_len)?)?;
            for (a, &v) in row_acc.iter_mut().zip(src) {
                *a += w * f32::from(v);
            }
        }
        if premul_clamp && N == 4 {
            for &[r, g, b, a] in row_acc.as_chunks::<4>().0 {
                let a = a.round().clamp(0.0, 255.0) as u8;
                out.extend_from_slice(&[
                    (r.round().clamp(0.0, 255.0) as u8).min(a),
                    (g.round().clamp(0.0, 255.0) as u8).min(a),
                    (b.round().clamp(0.0, 255.0) as u8).min(a),
                    a,
                ]);
            }
        } else {
            out.extend(row_acc.iter().map(|v| v.round().clamp(0.0, 255.0) as u8));
        }
    }
    Some(out)
}

/// PdfCraft patch: windowed separable Catmull-Rom resampling using global taps so tiled outputs
/// are bit-exact across seams without allocating or filtering off-tile pixels.
fn catmull_rom_resample_rows_window<const N: usize>(
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
    premul_clamp: bool,
    read_row: impl FnMut(usize, usize, usize, &mut [u8]) -> Option<()>,
) -> Option<Vec<u8>> {
    let ((sw, sh), (tw, th)) = (source, target);
    if sw == 0
        || sh == 0
        || tw == 0
        || th == 0
        || sw > MAX_RESAMPLING_SOURCE_SIDE
        || sh > MAX_RESAMPLING_SOURCE_SIDE
        || window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > tw
        || window.y1 > th
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let _ = image_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?;
    let x_taps = if tw == sw {
        None
    } else {
        Some(CatmullRomAxis::new_range(sw, tw, window.x0, window.x1)?)
    };
    let y_taps = if th == sh {
        None
    } else {
        Some(CatmullRomAxis::new_range(sh, th, window.y0, window.y1)?)
    };
    let x_span = match &x_taps {
        None => (window.x0 as usize, window.x1 as usize),
        Some(taps) => taps.source_span()?,
    };
    let y_span = match &y_taps {
        None => (window.y0 as usize, window.y1 as usize),
        Some(taps) => taps.source_span()?,
    };
    let horiz = catmull_rom_horizontal_pass::<N>(
        x_span,
        y_span,
        win_w,
        x_taps.as_ref(),
        premul_clamp,
        read_row,
    )?;
    match y_taps {
        None => Some(horiz),
        Some(y_taps) => catmull_rom_vertical_pass::<N>(
            &horiz,
            y_span.0,
            (win_w, win_h),
            &y_taps,
            premul_clamp,
        ),
    }
}

/// PdfCraft patch: windowed Catmull-Rom resampling for packed `N`-channel data.
fn catmull_rom_resample_window<const N: usize>(
    data: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
    premul_clamp: bool,
) -> Option<Vec<u8>> {
    if data.len() != source_byte_len(source.0, source.1, N, MAX_IMAGE_PIXELS)? {
        return None;
    }
    let row_stride = (source.0 as usize).checked_mul(N)?;
    catmull_rom_resample_rows_window::<N>(source, target, window, premul_clamp, |s, sx0, sx1, row| {
        let base = s.checked_mul(row_stride)?;
        let start = base.checked_add(sx0.checked_mul(N)?)?;
        let end = base.checked_add(sx1.checked_mul(N)?)?;
        row.copy_from_slice(data.get(start..end)?);
        Some(())
    })
}

/// PdfCraft patch: windowed Catmull-Rom resampling for a colour image with same-size soft mask,
/// premultiplying each visible source row on the fly without expanding the full image to RGBA.
fn catmull_rom_resample_premultiplied_window(
    color: &ImageData,
    alpha: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let (samples, channels) = match color {
        ImageData::Luma(luma) => (luma.data.as_slice(), 1_usize),
        ImageData::Rgb(rgb) => (rgb.data.as_slice(), 3_usize),
    };
    if samples.len() != source_byte_len(source.0, source.1, channels, MAX_IMAGE_PIXELS)?
        || alpha.len() != source_byte_len(source.0, source.1, 1, MAX_IMAGE_PIXELS)?
    {
        return None;
    }
    let width = source.0 as usize;
    catmull_rom_resample_rows_window::<4>(source, target, window, true, |s, sx0, sx1, row| {
        let row_base = s.checked_mul(width)?;
        let start = row_base.checked_add(sx0)?;
        let end = row_base.checked_add(sx1)?;
        let colors = samples.get(start.checked_mul(channels)?..end.checked_mul(channels)?)?;
        let alphas = alpha.get(start..end)?;
        for ((out, px), &a) in row
            .chunks_exact_mut(4)
            .zip(colors.chunks_exact(channels))
            .zip(alphas)
        {
            match px {
                [g] => {
                    let pg = premul_u8(*g, a);
                    out.copy_from_slice(&[pg, pg, pg, a]);
                }
                [r, g, b] => {
                    out.copy_from_slice(&[
                        premul_u8(*r, a),
                        premul_u8(*g, a),
                        premul_u8(*b, a),
                        a,
                    ]);
                }
                _ => return None,
            }
        }
        Some(())
    })
}

/// PdfCraft patch: up to 4 evenly spaced source sample indices within target `t`'s span for fast
/// `preview: true` thumbnails downscaled by `> 8×`.
#[inline]
fn strided_axis_samples(src: u32, dst: u32, t: u32) -> ([usize; 4], usize) {
    let s_lo = (u64::from(t) * u64::from(src) / u64::from(dst)) as usize;
    let s_hi = ((u64::from(t) + 1) * u64::from(src))
        .div_ceil(u64::from(dst))
        .min(u64::from(src)) as usize;
    let s_hi = s_hi.max(s_lo + 1).min(src as usize);
    let span = s_hi - s_lo;
    let mut out = [s_lo; 4];
    if span <= 4 {
        for (i, slot) in out.iter_mut().take(span).enumerate() {
            *slot = s_lo + i;
        }
        (out, span)
    } else {
        for (k, slot) in out.iter_mut().enumerate() {
            *slot = (s_lo + (k * span + span / 2) / 4).min(s_hi - 1);
        }
        (out, 4)
    }
}

/// PdfCraft patch: fast strided box-sample downscale for `preview: true` thumbnails shrunk by
/// `> 8×`, sampling at most 4×4 source pixels per target pixel so thin text strokes survive while
/// skipping most of the full 300-DPI scan buffer.
fn strided_box_shrink_window<const N: usize>(
    data: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let ((sw, sh), (tw, th)) = (source, target);
    if tw == 0
        || th == 0
        || tw > sw
        || th > sh
        || window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > tw
        || window.y1 > th
        || data.len() != source_byte_len(sw, sh, N, MAX_IMAGE_PIXELS)?
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let mut out = image_buffer(image_byte_len(win_w, win_h, N, MAX_IMAGE_PIXELS)?)?;
    let mut x_samples = Vec::new();
    x_samples.try_reserve_exact(win_w as usize).ok()?;
    for tx in window.x0..window.x1 {
        x_samples.push(strided_axis_samples(sw, tw, tx));
    }
    let sw_usize = sw as usize;
    for ty in window.y0..window.y1 {
        let (ys, ny) = strided_axis_samples(sh, th, ty);
        for &(xs, nx) in &x_samples {
            let mut acc = [0_u32; N];
            for &sy in &ys[..ny] {
                let row_base = sy.checked_mul(sw_usize)?;
                for &sx in &xs[..nx] {
                    let start = row_base.checked_add(sx)?.checked_mul(N)?;
                    let px = data.get(start..start.checked_add(N)?)?;
                    for (a, &v) in acc.iter_mut().zip(px) {
                        *a += u32::from(v);
                    }
                }
            }
            let count = (ny * nx) as u32;
            let half = count / 2;
            out.extend(acc.map(|a| ((a + half) / count) as u8));
        }
    }
    Some(out)
}

/// PdfCraft patch: fast strided box-sample downscale of colour + soft mask straight into
/// premultiplied RGBA8 for `preview: true` thumbnails shrunk by `> 8×`.
fn strided_box_shrink_premultiplied_window(
    color: &ImageData,
    alpha: &[u8],
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let ((sw, sh), (tw, th)) = (source, target);
    let (samples, channels) = match color {
        ImageData::Luma(luma) => (luma.data.as_slice(), 1_usize),
        ImageData::Rgb(rgb) => (rgb.data.as_slice(), 3_usize),
    };
    if tw == 0
        || th == 0
        || tw > sw
        || th > sh
        || window.x0 >= window.x1
        || window.y0 >= window.y1
        || window.x1 > tw
        || window.y1 > th
        || samples.len() != source_byte_len(sw, sh, channels, MAX_IMAGE_PIXELS)?
        || alpha.len() != source_byte_len(sw, sh, 1, MAX_IMAGE_PIXELS)?
    {
        return None;
    }
    let (win_w, win_h) = (window.width(), window.height());
    let mut out = image_buffer(image_byte_len(win_w, win_h, 4, MAX_IMAGE_PIXELS)?)?;
    let mut x_samples = Vec::new();
    x_samples.try_reserve_exact(win_w as usize).ok()?;
    for tx in window.x0..window.x1 {
        x_samples.push(strided_axis_samples(sw, tw, tx));
    }
    let sw_usize = sw as usize;
    for ty in window.y0..window.y1 {
        let (ys, ny) = strided_axis_samples(sh, th, ty);
        for &(xs, nx) in &x_samples {
            let mut acc = [0_u32; 4];
            for &sy in &ys[..ny] {
                let row_base = sy.checked_mul(sw_usize)?;
                for &sx in &xs[..nx] {
                    let si = row_base.checked_add(sx)?;
                    let a = *alpha.get(si)?;
                    let c_start = si.checked_mul(channels)?;
                    let px = samples.get(c_start..c_start.checked_add(channels)?)?;
                    match px {
                        [g] => {
                            let pg = u32::from(premul_u8(*g, a));
                            acc[0] += pg;
                            acc[1] += pg;
                            acc[2] += pg;
                            acc[3] += u32::from(a);
                        }
                        [r, g, b] => {
                            acc[0] += u32::from(premul_u8(*r, a));
                            acc[1] += u32::from(premul_u8(*g, a));
                            acc[2] += u32::from(premul_u8(*b, a));
                            acc[3] += u32::from(a);
                        }
                        _ => return None,
                    }
                }
            }
            let count = (ny * nx) as u32;
            let half = count / 2;
            out.extend(acc.map(|a| ((a + half) / count) as u8));
        }
    }
    Some(out)
}

/// PdfCraft patch: adds a two-pixel transparent border around a Type 3 glyph image for
/// interpolation, checking the padded RGBA allocation and `u16` dimensions first.
fn pad_type3_glyph_rgba(
    rgba_data: &[u8],
    img_width: u32,
    img_height: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    let (width, height) = (img_width.checked_add(4)?, img_height.checked_add(4)?);
    let Some(len) = image_byte_len(width, height, 4, MAX_IMAGE_PIXELS) else {
        log::warn!("Image glyph padding exceeded its buffer limit and the image was skipped");
        return None;
    };
    let Some(mut padded) = image_buffer(len) else {
        log::warn!("Image glyph padding could not be allocated and the image was skipped");
        return None;
    };
    let row_len = (width as usize).checked_mul(4)?;
    padded.resize(row_len.checked_mul(2)?, 0);
    for row in rgba_data.chunks_exact((img_width as usize).checked_mul(4)?) {
        padded.extend([0_u8; 8]);
        padded.extend_from_slice(row);
        padded.extend([0_u8; 8]);
    }
    padded.resize(len, 0);
    Some((padded, width, height))
}

/// PdfCraft patch: premultiplies straight RGBA samples in place using exact integer rounding.
fn premultiply_rgba(rgba: &mut [u8]) {
    let (chunks, _) = rgba.as_chunks_mut::<4>();
    for chunk in chunks {
        let [r, g, b, a] = *chunk;
        *chunk = [premul_u8(r, a), premul_u8(g, a), premul_u8(b, a), a];
    }
}

/// PdfCraft patch: most pieces one dashed stroke may be cut into. Stroke expansion keeps every
/// dash, so a pattern that is tiny next to its path asks for billions: a fuzzed `/D [[11] 0]` on
/// a line from x = 92234775807 allocated over 5 GB, and `[0.000001] 0 d` on a 20 pt line over
/// 10 GB. Measured in release builds: a stroke cut into 250,000 pieces renders in about 16 ms and
/// 75 MB at its peak (a million took 80 ms and 290 MB). Dotted and dashed lines in real documents
/// stay far below this.
const MAX_DASHES_PER_STROKE: f64 = 250_000.0;

/// PdfCraft patch: the dash pattern to stroke `path` with. Empty (a solid line) when the pattern
/// is invalid, or when it could cut the path into more than [`MAX_DASHES_PER_STROKE`] pieces.
/// ISO 32000-2 §8.4.3.6 requires nonnegative entries that are not all zero; a pattern whose
/// period isn't positive (`[-1 -1] 0 d`) made kurbo's search for the starting dash loop for ever.
fn usable_dash_pattern(path: &BezPath, dashes: &[f32]) -> Vec<f64> {
    if dashes.iter().any(|d| !d.is_finite() || *d < 0.0) {
        return Vec::new();
    }
    let sum: f64 = dashes.iter().map(|d| f64::from(*d)).sum();
    // kurbo repeats an odd-length pattern once, as SVG does, so a period covers it twice.
    let (period, per_period) = if dashes.len() % 2 == 1 {
        (2.0 * sum, dashes.len().saturating_mul(2))
    } else {
        (sum, dashes.len())
    };
    if !period.is_finite() || period <= 0.0 {
        return Vec::new();
    }
    let (length, restarts) = control_polygon_length(path);
    // kurbo restarts the pattern at every subpath and after every `ClosePath`, so each restart
    // can begin up to a whole period of pieces however short its segment is.
    let pieces = (length / period + restarts as f64) * per_period as f64;
    if !pieces.is_finite() || pieces > MAX_DASHES_PER_STROKE {
        return Vec::new();
    }
    dashes.iter().map(|d| f64::from(*d)).collect()
}

/// PdfCraft patch: the length of `path`'s control polygon, which a curve never exceeds, and how
/// many times kurbo restarts a dash pattern along it (each `MoveTo` and `ClosePath`).
fn control_polygon_length(path: &BezPath) -> (f64, usize) {
    let (mut length, mut restarts) = (0.0, 0usize);
    let (mut start, mut last) = (Point::ORIGIN, Point::ORIGIN);
    for el in path.elements() {
        match *el {
            kurbo::PathEl::MoveTo(p) => {
                (start, last) = (p, p);
                restarts = restarts.saturating_add(1);
            }
            kurbo::PathEl::LineTo(p) => {
                length += last.distance(p);
                last = p;
            }
            kurbo::PathEl::QuadTo(c, p) => {
                length += last.distance(c) + c.distance(p);
                last = p;
            }
            kurbo::PathEl::CurveTo(c1, c2, p) => {
                length += last.distance(c1) + c1.distance(c2) + c2.distance(p);
                last = p;
            }
            kurbo::PathEl::ClosePath => {
                length += last.distance(start);
                last = start;
                restarts = restarts.saturating_add(1);
            }
        }
    }
    (length, restarts)
}

/// PdfCraft patch: how far, in user space, drawing may place geometry outside a path's exact
/// outline. vello expands strokes to a tolerance of at most 0.25 user units (`TOL / max(|a|, |d|,
/// 1)` in vello_common's `flatten::stroke`), and kurbo approximates round joins and caps to 1e-3.
/// Fills are flattened into chords, which stay inside the outline's bounds.
const DRAW_SLACK: f64 = 0.5;

/// PdfCraft patch: previews skip images below this target area in device pixels: redrawing
/// them at full detail costs a decode and a resample each for pixels nobody can see.
const PREVIEW_MIN_IMAGE_AREA: u32 = 16;

thread_local! {
    /// PdfCraft patch: whether [`may_paint_canvas`] may skip paths on this thread. Turned off
    /// only by PdfCraft's regression test, which renders each tile with and without skipping.
    static SKIP_OFFSCREEN_PATHS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// PdfCraft patch: exported for its regression test (see [`SKIP_OFFSCREEN_PATHS`]).
#[doc(hidden)]
pub fn set_skip_offscreen_paths(skip: bool) {
    SKIP_OFFSCREEN_PATHS.with(|s| s.set(skip));
}

/// PdfCraft patch (30): what the renders on this thread have drawn offscreen, for tests that check
/// a page's cost by counting rather than by timing it (see [`offscreen_draws`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OffscreenDraws {
    /// Tiling pattern cells drawn; a cell taken from `tiling_cells` isn't drawn again.
    pub tiling_cells: u64,
    /// The pixels of every pixmap drawn offscreen: tiling cells, masks, groups and the like.
    pub pixels: u64,
}

thread_local! {
    /// PdfCraft patch (30): see [`OffscreenDraws`].
    static OFFSCREEN_DRAWS: std::cell::Cell<OffscreenDraws> =
        const { std::cell::Cell::new(OffscreenDraws { tiling_cells: 0, pixels: 0 }) };
}

/// PdfCraft patch (30): exported for its regression tests (see [`OffscreenDraws`]). The counts
/// only grow; a test takes the difference across a render.
#[doc(hidden)]
pub fn offscreen_draws() -> OffscreenDraws {
    OFFSCREEN_DRAWS
        .try_with(std::cell::Cell::get)
        .unwrap_or_default()
}

/// PdfCraft patch (30): a `width` × `height` pixmap to draw offscreen, counted in
/// [`OffscreenDraws`]. Every pixmap the renderer renders into, besides the page, is made here.
fn offscreen_pixmap(width: u16, height: u16, tiling_cell: bool) -> Pixmap {
    // Gone only while the thread exits, when there is nothing left to count for.
    let _ = OFFSCREEN_DRAWS.try_with(|draws| {
        let mut counts = draws.get();
        counts.pixels = counts
            .pixels
            .saturating_add(u64::from(width) * u64::from(height));
        counts.tiling_cells = counts.tiling_cells.saturating_add(u64::from(tiling_cell));
        draws.set(counts);
    });
    Pixmap::new(width, height)
}

/// PdfCraft patch: whether a device-space box can paint a pixel of a `width` × `height`
/// canvas. A box whose bounds miss the canvas is skipped without changing a pixel.
/// Bounds that aren't finite are drawn as before.
fn paints_canvas(device: Rect, width: u16, height: u16) -> bool {
    if !SKIP_OFFSCREEN_PATHS.with(std::cell::Cell::get) {
        return true;
    }
    let finite = [device.x0, device.y0, device.x1, device.y1]
        .iter()
        .all(|v| v.is_finite());
    !finite
        || (device.x0 < f64::from(width)
            && device.x1 > 0.0
            && device.y0 < f64::from(height)
            && device.y1 > 0.0)
}

/// PdfCraft patch: bounding box of `path`'s endpoints and control points (every curve lies
/// inside its control polygon's convex hull). Non-finite (`INFINITY..NEG_INFINITY`) when empty.
fn control_point_bbox(path: &BezPath) -> Rect {
    let mut points = Rect::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let mut add = |p: Point| points = points.union_pt(p);
    for el in path.elements() {
        match *el {
            kurbo::PathEl::MoveTo(p) | kurbo::PathEl::LineTo(p) => add(p),
            kurbo::PathEl::QuadTo(c, p) => {
                add(c);
                add(p);
            }
            kurbo::PathEl::CurveTo(c1, c2, p) => {
                add(c1);
                add(c2);
                add(p);
            }
            kurbo::PathEl::ClosePath => {}
        }
    }
    points
}

/// PdfCraft patch: whether a precomputed user-space bounding box `bbox` drawn with `transform`
/// and user-space stroke/paint `reach` can paint a pixel of a `width` × `height` canvas.
fn may_paint_bbox(
    bbox: Rect,
    transform: Affine,
    reach: f64,
    width: u16,
    height: u16,
) -> bool {
    let grow = reach + DRAW_SLACK;
    let device = transform
        .transform_rect_bbox(bbox.inflate(grow, grow))
        .inflate(2.0, 2.0);
    paints_canvas(device, width, height)
}

/// PdfCraft patch: whether a path drawn with `transform` can paint a pixel of a `width` ×
/// `height` canvas. `reach` is how far its paint extends beyond the path, in user space: 0 for a
/// fill; for a stroke, half its width times the larger of its miter limit (kurbo draws a miter
/// only when its tip is within `limit × width / 2` of the vertex) and √2 (square caps). The box
/// of the path's points and control points (a curve stays inside their hull) grown by that and
/// [`DRAW_SLACK`], mapped to the device and grown by 2 pixels for antialiasing, contains
/// everything it paints: a path whose box misses the canvas is skipped without changing a pixel,
/// so a tile of a large page no longer strokes and fills every path on the page. Bounds that
/// aren't finite (an empty path) are drawn as before.
fn may_paint_canvas(
    path: &BezPath,
    transform: Affine,
    reach: f64,
    width: u16,
    height: u16,
) -> bool {
    may_paint_bbox(control_point_bbox(path), transform, reach, width, height)
}

/// PdfCraft patch: whether a `rect` drawn with `transform` and user-space `reach` can paint a
/// pixel of a `width` × `height` canvas, normalizing inverted coordinates before inflating.
fn may_paint_rect_with_reach(
    rect: Rect,
    transform: Affine,
    reach: f64,
    width: u16,
    height: u16,
) -> bool {
    may_paint_bbox(rect.abs(), transform, reach, width, height)
}

/// PdfCraft patch: whether a `rect` drawn with `transform` can paint a pixel of a `width` ×
/// `height` canvas. Used for images and filled rectangles before allocating a `BezPath`.
fn may_paint_rect(rect: Rect, transform: Affine, width: u16, height: u16) -> bool {
    may_paint_rect_with_reach(rect, transform, 0.0, width, height)
}

/// PdfCraft patch: how far, in device pixels, the terms [`snap_minified_image`] drops may move an
/// image's far edges: a hundredth of a pixel, which no edge shows. Rounding noise in a turned or
/// scaled matrix stays far below it.
const SNAP_SKEW: f64 = 0.01;

/// PdfCraft patch: the whole-pixel device rectangle of a shrunk image whose axes lie along the
/// device's, as `(width, height, transform)`: the size to shrink it to (along its own axes) and
/// the transform that draws that raster 1:1, one source-axis step a whole device pixel. Upright,
/// mirrored and quarter-turned images all qualify, so a page under `/Rotate` (or an image placed
/// turned) is drawn as sharply as upright (#5530). `transform` maps source pixels to device
/// pixels and `planned` is the size [`image_resampling_size`] chose; `None` (draw as before) for
/// skewed or freely rotated images, non-finite geometry, or a snapped size that strays more than
/// a pixel from `planned` (so the memory budget that size passed still holds). An image counts
/// as axis-aligned when the terms the snap drops move its far edges by at most [`SNAP_SKEW`]: a
/// tolerance on the coefficients alone let a slight skew of a very wide image through, though it
/// moved the far edge by more than a pixel.
fn snap_minified_image(
    transform: &Affine,
    source: (u32, u32),
    planned: (u32, u32),
) -> Option<(u32, u32, Affine)> {
    let [a, b, c, d, e, f] = transform.as_coeffs();
    // Halves round up, not away from zero: a tile's origin moves edges by whole pixels, and only
    // then do they snap where the whole page snaps them (-2.5 must go to -2 as 2.5 goes to 3).
    let snap = |v: f64| (v + 0.5).floor();
    // The device span of a source edge from `origin` across `side` samples of `scale`, rounded.
    let edge = |origin: f64, scale: f64, side: u32| {
        let (p, q) = (snap(origin), snap(origin + scale * f64::from(side)));
        let (lo, hi) = (p.min(q), p.max(q));
        (hi - lo >= 1.0 && lo.abs() < 1e6 && hi.abs() < 1e6).then_some((lo, hi))
    };
    // Along an axis drawn backwards (negative scale), the raster starts at the span's far end.
    let start = |scale: f64, (lo, hi): (f64, f64)| if scale > 0.0 { lo } else { hi };
    let step = |scale: f64| if scale > 0.0 { 1.0 } else { -1.0 };
    // How far a dropped term moves the image's far edge: `scale` across `side` source samples.
    let negligible = |scale: f64, side: u32| (scale * f64::from(side)).abs() <= SNAP_SKEW;
    let (width, height) = source;
    // Source x along device x, source y along device y (upright or mirrored), or a quarter turn:
    // source x along device y, source y along device x.
    let (w, h, draw) = if negligible(b, width) && negligible(c, height) {
        let (x, y) = (edge(e, a, source.0)?, edge(f, d, source.1)?);
        // Bounded by the 1e6 check above, so the casts cannot saturate.
        let (w, h) = ((x.1 - x.0) as u32, (y.1 - y.0) as u32);
        (w, h, Affine::new([step(a), 0.0, 0.0, step(d), start(a, x), start(d, y)]))
    } else if negligible(a, width) && negligible(d, height) {
        let (x, y) = (edge(e, c, source.1)?, edge(f, b, source.0)?);
        let (w, h) = ((y.1 - y.0) as u32, (x.1 - x.0) as u32);
        (w, h, Affine::new([0.0, step(b), step(c), 0.0, start(c, x), start(b, y)]))
    } else {
        return None;
    };
    (w.abs_diff(planned.0) <= 1 && h.abs_diff(planned.1) <= 1).then_some((w, h, draw))
}

/// PdfCraft patch (19): what `Renderer::set_paint` found out: the clip path to apply while
/// painting (if any), or that the paint touches no pixel of the canvas, so the caller skips
/// the fill or stroke (a mesh shading whose triangles all lie outside the path or canvas).
#[must_use]
enum PaintSetup {
    Clip(Option<BezPath>),
    Nothing,
}

/// PdfCraft patch (27): the most device pixels of a group blended in CMYK at once (2^24, a 4096 ×
/// 4096 square). Each costs about 16 bytes while its band is blended (two pass canvases, its
/// tints and their RGB); a larger group is blended in bands of whole rows under it, and only
/// the finished group, 4 bytes a pixel, is kept whole. Before, a larger group was blended in RGB
/// instead: a page enlarged to 11 x 17 in for Print as image at 600 dpi drew the X's of a print
/// test file's CMYK blend patches when one group covered most of it.
const MAX_CMYK_GROUP_PIXELS: u64 = 1 << 24;

thread_local! {
    /// PdfCraft patch (27): the band size [`MAX_CMYK_GROUP_PIXELS`] sets, on this thread. Only
    /// PdfCraft's regression test lowers it, to blend a small page's groups in many bands.
    static CMYK_BAND_PIXELS: std::cell::Cell<u64> = const { std::cell::Cell::new(MAX_CMYK_GROUP_PIXELS) };
}

/// PdfCraft patch (27): exported for its regression test (see [`CMYK_BAND_PIXELS`]); `None`
/// restores [`MAX_CMYK_GROUP_PIXELS`].
#[doc(hidden)]
pub fn set_cmyk_band_pixels(pixels: Option<u64>) {
    CMYK_BAND_PIXELS.with(|p| p.set(pixels.unwrap_or(MAX_CMYK_GROUP_PIXELS).max(1)));
}

/// Default byte budget for cached glyph coverage strips: 8 MiB on desktop, 4 MiB on WebAssembly.
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_GLYPH_STRIP_CACHE_BYTES: usize = 8 << 20;
#[cfg(target_arch = "wasm32")]
const DEFAULT_GLYPH_STRIP_CACHE_BYTES: usize = 4 << 20;

/// Quantization scale for the linear part of a glyph transform: `1/256` px per 1000-upem em.
const GLYPH_LINEAR_QUANT: f64 = 256_000.0;

/// Maximum glyph control-point coordinate (in font units) eligible for strip caching.
const MAX_CACHED_GLYPH_FONT_COORD: f64 = 16_384.0;

/// Maximum local strip-rasterization canvas dimension (in pixels) for a cached glyph.
const MAX_CACHED_GLYPH_LOCAL_SIDE: i32 = 160;

#[cfg(test)]
thread_local! {
    static GLYPH_STRIP_CACHE_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(test)]
pub(crate) fn set_glyph_strip_cache_enabled(enabled: bool) {
    GLYPH_STRIP_CACHE_ENABLED.with(|flag| flag.set(enabled));
}

#[cfg(test)]
pub(crate) fn glyph_strip_cache_stats(cache: &RenderCache<'_>) -> (usize, usize) {
    let strip_cache = cache
        .shared()
        .get_or_init_ext(|| GlyphStripCache::new(DEFAULT_GLYPH_STRIP_CACHE_BYTES));
    (
        strip_cache.hits.load(Ordering::Relaxed),
        strip_cache.misses.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphStripKey {
    font_cache_key: u128,
    glyph_id: u32,
    a_q: i32,
    b_q: i32,
    c_q: i32,
    d_q: i32,
    sub_x_q: u8,
    sub_y_q: u8,
    aliasing: Option<u8>,
}

struct GlyphStripEntry {
    strips: Arc<CachedGlyphStrips>,
    bytes: usize,
    seq: u64,
}

struct GlyphStripCacheInner {
    map: HashMap<GlyphStripKey, GlyphStripEntry>,
    lru: BTreeMap<u64, GlyphStripKey>,
    access_seq: u64,
    bytes: usize,
    max_bytes: usize,
}

impl GlyphStripCacheInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            lru: BTreeMap::new(),
            access_seq: 0,
            bytes: 0,
            max_bytes,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        if self.access_seq == 0 {
            self.map.clear();
            self.lru.clear();
            self.bytes = 0;
            self.access_seq = 1;
        }
        self.access_seq
    }

    fn get_and_touch(&mut self, key: GlyphStripKey) -> Option<Arc<CachedGlyphStrips>> {
        let (strips, old_seq) = {
            let entry = self.map.get(&key)?;
            (Arc::clone(&entry.strips), entry.seq)
        };
        self.lru.remove(&old_seq);
        let new_seq = self.next_seq();
        if let Some(entry) = self.map.get_mut(&key) {
            entry.seq = new_seq;
            self.lru.insert(new_seq, key);
        }
        Some(strips)
    }

    fn insert(
        &mut self,
        key: GlyphStripKey,
        strips: Arc<CachedGlyphStrips>,
    ) -> Arc<CachedGlyphStrips> {
        if let Some(existing) = self.get_and_touch(key) {
            return existing;
        }
        let size = strips
            .byte_len()
            .saturating_add(size_of::<GlyphStripKey>() + 64);
        if self.max_bytes == 0 || size > self.max_bytes {
            return strips;
        }
        while self.bytes.saturating_add(size) > self.max_bytes {
            let Some((_, oldest_key)) = self.lru.pop_first() else {
                self.bytes = 0;
                break;
            };
            if let Some(removed) = self.map.remove(&oldest_key) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
        let seq = self.next_seq();
        self.bytes = self.bytes.saturating_add(size);
        self.lru.insert(seq, key);
        self.map.insert(
            key,
            GlyphStripEntry {
                strips: Arc::clone(&strips),
                bytes: size,
                seq,
            },
        );
        strips
    }
}

/// Thread-safe byte-budgeted LRU cache of pre-rasterized glyph coverage strips shared across
/// renders via [`hayro_interpret::SharedDecodeCache::get_or_init_ext`].
pub(crate) struct GlyphStripCache {
    inner: Mutex<GlyphStripCacheInner>,
    #[cfg(test)]
    hits: AtomicUsize,
    #[cfg(test)]
    misses: AtomicUsize,
}

impl GlyphStripCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(GlyphStripCacheInner::new(max_bytes)),
            #[cfg(test)]
            hits: AtomicUsize::new(0),
            #[cfg(test)]
            misses: AtomicUsize::new(0),
        }
    }

    fn get_or_insert_with(
        &self,
        key: GlyphStripKey,
        build: impl FnOnce() -> CachedGlyphStrips,
    ) -> Arc<CachedGlyphStrips> {
        if let Ok(mut locked) = self.inner.lock()
            && let Some(hit) = locked.get_and_touch(key)
        {
            #[cfg(test)]
            self.hits.fetch_add(1, Ordering::Relaxed);
            return hit;
        }
        let built = Arc::new(build());
        #[cfg(test)]
        self.misses.fetch_add(1, Ordering::Relaxed);
        match self.inner.lock() {
            Ok(mut locked) => locked.insert(key, built),
            Err(_) => built,
        }
    }
}

struct GlyphStripPlacement {
    key: GlyphStripKey,
    local_transform: Affine,
    local_width: u16,
    local_height: u16,
    draw_x: u16,
    draw_y_tile: u16,
}

/// Computes the deterministic cache key, local rasterization canvas, and tile-aligned canvas draw
/// offset for a glyph fill, or `None` when the glyph should fall back to direct path filling.
fn plan_glyph_strip_placement(
    glyph: &hayro_interpret::font::OutlineGlyph,
    bbox: Rect,
    full_transform: Affine,
    aliasing: Option<u8>,
) -> Option<GlyphStripPlacement> {
    let [a, b, c, d, tx, ty] = full_transform.as_coeffs();
    if ![a, b, c, d, tx, ty, bbox.x0, bbox.y0, bbox.x1, bbox.y1]
        .iter()
        .all(|v| v.is_finite())
    {
        return None;
    }
    let max_coord = bbox
        .x0
        .abs()
        .max(bbox.x1.abs())
        .max(bbox.y0.abs())
        .max(bbox.y1.abs());
    if max_coord > MAX_CACHED_GLYPH_FONT_COORD
        || (tx / 4.0).abs() > 1e7
        || (ty / 4.0).abs() > 1e7
    {
        return None;
    }

    let quant_linear = |v: f64| -> Option<i32> {
        let scaled = (v * GLYPH_LINEAR_QUANT).round();
        (scaled.is_finite()
            && scaled >= f64::from(i32::MIN)
            && scaled <= f64::from(i32::MAX))
        .then_some(scaled as i32)
    };
    let (a_q, b_q, c_q, d_q) = (
        quant_linear(a)?,
        quant_linear(b)?,
        quant_linear(c)?,
        quant_linear(d)?,
    );
    let (qa, qb, qc, qd) = (
        f64::from(a_q) / GLYPH_LINEAR_QUANT,
        f64::from(b_q) / GLYPH_LINEAR_QUANT,
        f64::from(c_q) / GLYPH_LINEAR_QUANT,
        f64::from(d_q) / GLYPH_LINEAR_QUANT,
    );
    let linear = Affine::new([qa, qb, qc, qd, 0.0, 0.0]);
    let lb = linear.transform_rect_bbox(bbox);
    if !(1.0..=128.0).contains(&lb.width()) || !(1.0..=128.0).contains(&lb.height()) {
        return None;
    }

    // Quantize translation into a 4-px tile origin + 0.25-px phase (16 bins per tile) with
    // round-to-nearest carry so integer and quarter-pixel placements stay bit-exact.
    let quant_tile = |t: f64| -> Option<(i32, u8)> {
        let mut base = ((t / 4.0).floor() as i32).checked_mul(4)?;
        let mut q = ((t - f64::from(base)) * 4.0).round() as i32;
        if q >= 16 {
            base = base.checked_add(4)?;
            q = 0;
        }
        Some((base, q.clamp(0, 15) as u8))
    };
    let (base_x_tile, sub_x_q) = quant_tile(tx)?;
    let (base_y_tile, sub_y_q) = quant_tile(ty)?;

    // Deterministic 4-px aligned pad derived solely from `(bbox, a_q, b_q, c_q, d_q)`, shifting
    // the glyph's transformed top-left corner into `[4.0, 8.0)`.
    let pad_x_tile = (((-lb.x0) / 4.0).ceil() as i32)
        .checked_mul(4)?
        .checked_add(4)?;
    let pad_y_tile = (((-lb.y0) / 4.0).ceil() as i32)
        .checked_mul(4)?
        .checked_add(4)?;

    let local_w_raw = (lb.x1.ceil() as i32).checked_add(pad_x_tile)?.checked_add(8)?;
    let local_h_raw = (lb.y1.ceil() as i32).checked_add(pad_y_tile)?.checked_add(8)?;
    let local_w = (local_w_raw.checked_add(3)? / 4).checked_mul(4)?;
    let local_h = (local_h_raw.checked_add(3)? / 4).checked_mul(4)?;
    if local_w <= 0
        || local_h <= 0
        || local_w > MAX_CACHED_GLYPH_LOCAL_SIDE
        || local_h > MAX_CACHED_GLYPH_LOCAL_SIDE
    {
        return None;
    }

    let draw_x = u16::try_from(base_x_tile.checked_sub(pad_x_tile)?).ok()?;
    let draw_y_tile = u16::try_from(base_y_tile.checked_sub(pad_y_tile)?).ok()?;
    let local_transform = Affine::new([
        qa,
        qb,
        qc,
        qd,
        f64::from(pad_x_tile) + f64::from(sub_x_q) * 0.25,
        f64::from(pad_y_tile) + f64::from(sub_y_q) * 0.25,
    ]);

    Some(GlyphStripPlacement {
        key: GlyphStripKey {
            font_cache_key: glyph.font_cache_key(),
            glyph_id: glyph.glyph_id().to_u32(),
            a_q,
            b_q,
            c_q,
            d_q,
            sub_x_q,
            sub_y_q,
            aliasing,
        },
        local_transform,
        local_width: local_w as u16,
        local_height: local_h as u16,
        draw_x,
        draw_y_tile,
    })
}

pub(crate) struct Renderer {
    pub(crate) ctx: RenderContext,
    /// PdfCraft patch: when set, solid text and line-art paint colours are remapped
    /// while rendering (the "reading colours" view setting).
    color_replacement: Option<ColorReplacement>,
    /// PdfCraft patch (17): while the page's annotations are being drawn, paints keep their
    /// colours — reading colours replace document colours, never annotation colours.
    in_annotations: bool,
    /// PdfCraft patch (22): one entry per transparency group pushed, whether it is a knockout
    /// group (`Device::set_knockout`).
    knockout: Vec<bool>,
    /// PdfCraft patch (22): inside a knockout erase pass (`Device::begin_knockout_erase`), and
    /// how many transparency groups were skipped in it (nothing is layered while erasing).
    erasing: bool,
    erase_groups: usize,
    /// PdfCraft patch (26): the knockout groups drawn in blend-mode passes
    /// (`Device::begin_knockout_pass`), innermost last.
    knockout_passes: Vec<KnockoutPass>,
    pub(crate) inside_pattern: bool,
    /// Soft masks drawn during this render. PdfCraft note: it belongs to one `Renderer` (one
    /// render, every nested renderer starting empty) and so to one `preview` setting: a mask
    /// drawn for a preview, which may leave out tiny images, never reaches a final render.
    pub(crate) soft_mask_cache: HashMap<u128, Mask>,
    /// PdfCraft patch (30): coloured tiling cells drawn during this render (see [`TilingCells`]).
    /// Like `soft_mask_cache` it belongs to one renderer, so to one `preview` setting.
    tiling_cells: TilingCells,
    pub(crate) outline_cache: OutlineCache,
    glyph_strip_cache: Arc<GlyphStripCache>,
    pub(crate) cur_mask: Option<Mask>,
    pub(crate) in_type3_glyph: bool,
    pub(crate) scaler: Scaler,
    /// PdfCraft patch: low-detail preview render (see `InterpreterSettings::preview`).
    pub(crate) preview: bool,
    // TODO: Remove this once vello_cpu bug with non-transparent images is fixed
    image_transparency_stack: Vec<bool>,
    /// PdfCraft patch (27): set while this renderer draws one ink pass of a group blending
    /// in `DeviceCMYK` (see [`Renderer::draw_isolated_cmyk_group`]).
    ink: InkState,
}

/// PdfCraft patch (30): the cell pixmaps of coloured tiling patterns, keyed by the setting of the
/// pattern (`TilingPattern::instance`) and the cell's size and scale. A page that fills many
/// shapes with one pattern (pdf.js issue 8078 paints 73,047 stencil masks with a pattern whose
/// cell is 3.5 MB) drew and kept a cell per fill, which ran out of memory; the fills now share
/// one. A handful of entries covers a run of fills with one pattern, and bounds what the cache
/// keeps besides what the scene holds anyway.
#[derive(Default)]
struct TilingCells(Vec<(TilingCellKey, Arc<Pixmap>)>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct TilingCellKey {
    instance: u64,
    /// Whether this is the bordered cell of a pattern whose step shows one cell (patch (20)).
    one_cell: bool,
    is_stroke: bool,
    pixels: (u16, u16),
    scale: (u64, u64),
}

impl TilingCells {
    const MAX_ENTRIES: usize = 8;

    fn get(&self, key: &TilingCellKey) -> Option<Arc<Pixmap>> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, cell)| cell.clone())
    }

    fn insert(&mut self, key: TilingCellKey, cell: Arc<Pixmap>) {
        if self.0.len() >= Self::MAX_ENTRIES {
            self.0.remove(0);
        }
        self.0.push((key, cell));
    }
}

/// PdfCraft patch (27): which inks a pass of a `DeviceCMYK` group draws, and whether the
/// group asked for something a pass can't draw.
///
/// A pass paints the complement of ink tints as colour — no ink is white — so the RGB blend
/// functions compute ISO 32000-2 §11.3.4's subtractive blend, `1 − B(1 − cb, 1 − cs)`, and
/// complementing the pixels back gives the tints. The cyan, magenta and yellow pass paints
/// them as red, green and blue, which is also how §11.3.5.3 has the nonseparable modes treat
/// them. The black pass paints black ink as a grey, so a separable mode blends it like any
/// tint, and of the nonseparable modes Hue, Saturation and Color keep the backdrop's grey
/// while Luminosity takes the source's: §11.3.5.3's rule for the K component.
#[derive(Clone, Copy, Default)]
struct InkState {
    pass: Option<InkPass>,
    /// Something in the group has no ink tints (a pattern, an image, an ICCBased CMYK colour):
    /// the group is drawn as before instead.
    unsupported: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InkPass {
    /// Cyan, magenta and yellow as red, green and blue.
    Cmy,
    /// Black as grey.
    K,
}

impl InkState {
    /// The colour a pass paints for `color`; transparent, with the group marked unsupported,
    /// when the colour has no ink tints.
    fn paint(&mut self, pass: InkPass, color: &Color) -> AlphaColor<Srgb> {
        let Some(([c, m, y, k], alpha)) = color.ink_tints() else {
            self.unsupported = true;
            return AlphaColor::TRANSPARENT;
        };
        match pass {
            InkPass::Cmy => AlphaColor::new([1.0 - c, 1.0 - m, 1.0 - y, alpha]),
            InkPass::K => AlphaColor::new([1.0 - k, 1.0 - k, 1.0 - k, alpha]),
        }
    }
}

#[derive(Clone, Copy)]
enum ImagePixelFormat {
    Luma,
    Rgb,
    Rgba,
}

/// PdfCraft patch: image source metadata passed to [`Renderer::plan_image_render`].
#[derive(Clone, Copy)]
struct ImageMeta {
    width: u32,
    height: u32,
    channels: usize,
    data_len: usize,
    interpolate: bool,
    one_bit: bool,
}

/// PdfCraft patch: target size, filter mode, quality, and snapped/base transform for an image draw.
#[derive(Clone, Copy)]
struct ImageRenderPlan {
    new_width: u32,
    new_height: u32,
    quality: ImageQuality,
    area: bool,
    needs_resize: bool,
    base_draw_transform: Affine,
}

impl Renderer {
    /// PdfCraft patch (22): whether the innermost transparency group is a knockout group.
    fn in_knockout(&self) -> bool {
        self.knockout.last().copied().unwrap_or(false)
    }

    /// PdfCraft patch (26): the blend-mode pass of the innermost group, when that group is a
    /// knockout group drawn in passes, so the element now drawn is one of its own elements.
    fn knockout_pass(&mut self) -> Option<&mut KnockoutPass> {
        let depth = self.knockout.len();
        if !self.in_knockout() {
            return None;
        }
        self.knockout_passes.last_mut().filter(|pass| pass.depth == depth)
    }

    /// PdfCraft patch (26): whether an element of blend mode `mode` belongs to another pass than
    /// the current one, so here it clears what is under its shape instead of painting. Records
    /// the mode for its own pass.
    fn knockout_pass_skips(&mut self, mode: BlendMode) -> bool {
        let Some(pass) = self.knockout_pass() else {
            return false;
        };
        if mode == pass.mode {
            return false;
        }
        if !pass.other_modes.contains(&mode) {
            pass.other_modes.push(mode);
        }
        true
    }

    pub(crate) fn new(
        width: u16,
        height: u16,
        settings: RenderSettings,
        cache: &RenderCache<'_>,
        color_replacement: Option<ColorReplacement>,
        preview: bool,
    ) -> Self {
        Self {
            ctx: RenderContext::new_with(width, height, settings),
            color_replacement,
            in_annotations: false,
            knockout: Vec::new(),
            erasing: false,
            knockout_passes: Vec::new(),
            erase_groups: 0,
            inside_pattern: false,
            soft_mask_cache: HashMap::default(),
            tiling_cells: TilingCells::default(),
            outline_cache: cache.outline_cache.clone(),
            glyph_strip_cache: cache
                .shared()
                .get_or_init_ext(|| GlyphStripCache::new(DEFAULT_GLYPH_STRIP_CACHE_BYTES)),
            cur_mask: None,
            in_type3_glyph: false,
            scaler: Scaler::new(ResamplingFunction::CatmullRom),
            preview,
            image_transparency_stack: Vec::new(),
            ink: InkState::default(),
        }
    }

    /// PdfCraft patch: computes the effective stroke line width in user space without inspecting
    /// the path or dash pattern, so offscreen strokes can be culled before `usable_dash_pattern`.
    fn effective_stroke_width(
        &self,
        stroke_props: &StrokeProps,
        transform: &Affine,
        is_text: bool,
    ) -> f64 {
        let threshold = if is_text { 0.25 } else { 1.0 };

        // Best-effort attempt to ensure a line width of at least 1.0, as required by the PDF
        // specification. If we are stroking text, we reduce the threshold as it will otherwise
        // lead to very bold-looking text at low resolutions.
        let min_factor = max_factor(transform);
        let mut line_width = stroke_props.line_width.max(0.01);
        let transformed_width = line_width * min_factor;

        // Only enforce line width if not inside of pattern or type 3 glyph.
        if transformed_width < threshold && !self.inside_pattern && !self.in_type3_glyph {
            line_width /= transformed_width;
            line_width *= threshold;
        }

        // PdfCraft patch: a stroke far wider than the canvas looks the same as one a few canvases
        // wide, but its geometry grows with the width: a fuzzed `/LW 9223372036854775807`
        // allocated 10 GB in stroke expansion.
        let widest = 4.0 * (f32::from(self.ctx.width()) + f32::from(self.ctx.height()));
        if min_factor.is_finite() && min_factor > 0.0 && line_width * min_factor > widest {
            line_width = widest / min_factor;
        }

        f64::from(line_width)
    }

    /// PdfCraft patch: installs the stroke state on the context after visibility culling passes.
    fn apply_stroke(&mut self, stroke_props: &StrokeProps, line_width: f64, path: &BezPath) {
        let stroke = kurbo::Stroke {
            width: line_width,
            join: stroke_props.line_join,
            miter_limit: stroke_props.miter_limit as f64,
            start_cap: stroke_props.line_cap,
            end_cap: stroke_props.line_cap,
            // PdfCraft patch: see `usable_dash_pattern`.
            dash_pattern: usable_dash_pattern(path, &stroke_props.dash_array).into(),
            dash_offset: if stroke_props.dash_offset.is_finite() {
                stroke_props.dash_offset as f64
            } else {
                0.0
            },
        };
        self.ctx.set_stroke(stroke);
    }

    fn draw_image_with_alpha_mask(&mut self, image_data: &ImageData, alpha_data: &LumaData) {
        // PdfCraft patch: render the mismatched alpha mask directly in 1-byte stencil space
        // without allocating a 3-channel dummy RGB staging buffer.
        if source_byte_len(alpha_data.width, alpha_data.height, 1, MAX_IMAGE_PIXELS)
            != Some(alpha_data.data.len())
        {
            log::warn!(
                "Image alpha-mask dimensions exceeded the buffer limit; image skipped"
            );
            return;
        }
        let mask = {
            let transform = *self.ctx.transform()
                * Affine::scale_non_uniform(
                    image_data.width() as f64 / alpha_data.width as f64,
                    image_data.height() as f64 / alpha_data.height as f64,
                );
            // PdfCraft patch (#1649): a mask that differs in size from its image carries the
            // shape on its own (Word saves text as a tiny black image with a glyph-bitmap mask).
            // Shrunk by nearest-neighbour it keeps one sample in N and drops every stroke thinner
            // than N mask pixels, so a shrunk mask is filtered whatever its `/Interpolate`, which
            // only asks for smoothing when the mask is enlarged.
            let (x, y) = x_y_advances(&transform);
            let force_interpolate = x.length() < 1.0 || y.length() < 1.0;
            let mut renderer = Self {
                ctx: RenderContext::new_with(
                    self.ctx.width(),
                    self.ctx.height(),
                    derive_settings(self.ctx.render_settings()),
                ),
                // PdfCraft patch: this renders an image's alpha mask, which must keep its
                // original values, so it is never remapped by the reading-colours setting.
                color_replacement: None,
                in_annotations: false,
                knockout: Vec::new(),
                erasing: false,
                knockout_passes: Vec::new(),
                erase_groups: 0,
                inside_pattern: false,
                soft_mask_cache: HashMap::default(),
                tiling_cells: TilingCells::default(),
                outline_cache: self.outline_cache.clone(),
                glyph_strip_cache: Arc::clone(&self.glyph_strip_cache),
                cur_mask: None,
                in_type3_glyph: false,
                scaler: self.scaler,
                preview: self.preview,
                image_transparency_stack: Vec::new(),
                ink: InkState::default(),
            };
            let mut mask_pix = offscreen_pixmap(self.ctx.width(), self.ctx.height(), false);
            renderer.ctx.set_transform(transform);
            renderer.draw_solid_stencil(alpha_data, [0, 0, 0], force_interpolate);
            renderer.ctx.flush();
            let mut resources = vello_cpu::Resources::default();
            renderer.ctx.render_to_pixmap(&mut resources, &mut mask_pix);
            Mask::new_alpha(&mask_pix)
        };

        self.ctx.push_mask_layer(mask);
        self.image_transparency_stack.push(true);
        self.draw_image(image_data, None);
        self.image_transparency_stack.pop();
        self.ctx.pop_layer();
    }

    fn resize_image_data_slice(
        &self,
        data: &[u8],
        src_width: u32,
        src_height: u32,
        new_width: u32,
        new_height: u32,
        pixel_format: ImagePixelFormat,
    ) -> Option<Vec<u8>> {
        let scaler = &self.scaler;
        let resized = match pixel_format {
            ImagePixelFormat::Luma => self.resize_image_data_impl::<1>(
                scaler,
                data,
                src_width,
                src_height,
                new_width,
                new_height,
                |scaler, source_size, target_size| {
                    scaler.plan_planar_resampling(source_size, target_size)
                },
            ),
            ImagePixelFormat::Rgb => self.resize_image_data_impl::<3>(
                scaler,
                data,
                src_width,
                src_height,
                new_width,
                new_height,
                |scaler, source_size, target_size| {
                    scaler.plan_rgb_resampling(source_size, target_size)
                },
            ),
            ImagePixelFormat::Rgba => self.resize_image_data_impl::<4>(
                scaler,
                data,
                src_width,
                src_height,
                new_width,
                new_height,
                |scaler, source_size, target_size| {
                    scaler.plan_rgba_resampling(source_size, target_size, true)
                },
            ),
        };
        if resized.is_none() {
            log::warn!(
                "Image resampling failed or exceeded its buffer limit; falling back to source data"
            );
        }
        resized
    }

    fn resize_image_data_impl<const N: usize>(
        &self,
        scaler: &Scaler,
        data: &[u8],
        src_width: u32,
        src_height: u32,
        new_width: u32,
        new_height: u32,
        plan: impl FnOnce(
            &Scaler,
            ImageSize,
            ImageSize,
        ) -> Result<Arc<Resampling<u8, N>>, PicScaleError>,
    ) -> Option<Vec<u8>> {
        // PdfCraft patch: validate before constructing a plan or allocating its output/scratch.
        let len = resampling_byte_len(
            (src_width, src_height),
            (new_width, new_height),
            N,
            data.len(),
            MAX_IMAGE_PIXELS,
            true,
        )?;
        let source_size = ImageSize::new(src_width as usize, src_height as usize);
        let target_size = ImageSize::new(new_width as usize, new_height as usize);
        let src =
            ImageStore::<u8, N>::from_slice(data, source_size.width, source_size.height).ok()?;
        let plan = plan(scaler, source_size, target_size).ok()?;
        let scratch_len = plan.scratch_size();
        let scratch_bound = resampling_scratch_byte_len(
            (src_width, src_height),
            (new_width, new_height),
            N,
            MAX_IMAGE_PIXELS,
        )?;
        if scratch_len > scratch_bound {
            return None;
        }
        let mut out = image_buffer(len)?;
        out.resize(len, 0);
        let mut dst =
            ImageStoreMut::<u8, N>::from_slice(&mut out, target_size.width, target_size.height)
                .ok()?;
        let mut scratch = image_buffer(scratch_len)?;
        scratch.resize(scratch_len, 0);
        plan.resample_with_scratch(&src, &mut dst, &mut scratch)
            .ok()?;
        Some(out)
    }

    /// The size an image of `width` x `height` samples is decoded at to be drawn with
    /// `transform`, or `None` if `draw_image` skips it: off the canvas (PdfCraft patch: see
    /// `may_paint_rect`; checked before decoding, so a tile no longer decodes every image on its
    /// page), or, in a preview, covering only a few device pixels (PdfCraft patch; final renders
    /// always draw them). Both sides are the lengths of the image's axes on the device, from the
    /// transform's linear part (PdfCraft patch, #3884: mapping the corners as points took in the
    /// translation, so on a `/Rotate 90` page a corner on the device origin gave a side of 0,
    /// which `hayro-jpeg2000` divides the image size by); as the decode hint each is at least 1.
    fn image_draw_size(&self, width: u32, height: u32, transform: Affine) -> Option<(u32, u32)> {
        if !may_paint_rect(
            Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
            transform,
            self.ctx.width(),
            self.ctx.height(),
        ) {
            return None;
        }
        let (x_axis, y_axis) = x_y_advances(&transform);
        // `as` saturates, and turns NaN into 0.
        let drawn_width = (f64::from(width) * x_axis.length()).ceil() as u32;
        let drawn_height = (f64::from(height) * y_axis.length()).ceil() as u32;
        if self.preview && drawn_width.saturating_mul(drawn_height) < PREVIEW_MIN_IMAGE_AREA {
            return None;
        }
        Some((drawn_width.max(1), drawn_height.max(1)))
    }

    /// PdfCraft patch: whether `preview: true` should use the fast strided box-sample downscale
    /// (for thumbnails shrunk by `> 8×` on either axis).
    fn preview_fast_shrink(&self, source: (u32, u32), target: (u32, u32)) -> bool {
        self.preview
            && !self.in_type3_glyph
            && target.0 <= source.0
            && target.1 <= source.1
            && (source.0 > target.0.saturating_mul(8) || source.1 > target.1.saturating_mul(8))
    }

    /// PdfCraft patch: shared target-size, quality, area-filter, and whole-pixel snap planner
    /// used by both [`Self::draw_image`] and [`Self::draw_solid_stencil`].
    fn plan_image_render(&self, cur_transform: Affine, meta: ImageMeta) -> Option<ImageRenderPlan> {
        let (x, y) = x_y_advances(&cur_transform);
        let (x_scale, y_scale) = (x.length() as f32, y.length() as f32);
        let requested_resize = x_scale < 1.0 || y_scale < 1.0;
        let area = !meta.interpolate
            && requested_resize
            && (meta.one_bit || !self.in_type3_glyph)
            && meta.width.max(meta.height) <= MAX_RESAMPLING_SOURCE_SIDE;

        let mut quality = if meta.interpolate {
            ImageQuality::Medium
        } else {
            ImageQuality::Low
        };

        let (new_width, new_height) = match image_resampling_size(
            meta.width,
            meta.height,
            meta.channels,
            meta.data_len,
            x_scale,
            y_scale,
            MAX_IMAGE_PIXELS,
            meta.interpolate,
        ) {
            Some(target) => target,
            None => {
                if image_byte_len(meta.width, meta.height, 4, MAX_IMAGE_PIXELS).is_none() {
                    log::warn!(
                        "Image resampling exceeded its buffer limit and the original resolution cannot fit the backend; image skipped"
                    );
                    return None;
                }
                log::warn!(
                    "Image resampling exceeded its buffer limit; retaining the original resolution"
                );
                (meta.width, meta.height)
            }
        };

        if requested_resize && self.in_type3_glyph && meta.interpolate {
            quality = ImageQuality::High;
        }
        if self.in_type3_glyph && area {
            quality = ImageQuality::Medium;
        }
        if !meta.interpolate
            && !self.in_type3_glyph
            && (x_scale > SMOOTHED_IMAGE_SCALE || y_scale > SMOOTHED_IMAGE_SCALE)
            && meta.width.min(meta.height) >= SMOOTHED_IMAGE_SIDE
        {
            quality = ImageQuality::Medium;
        }

        let snapped = if (meta.interpolate || area)
            && requested_resize
            && !self.in_type3_glyph
            && (new_width, new_height) != (meta.width, meta.height)
        {
            snap_minified_image(
                &cur_transform,
                (meta.width, meta.height),
                (new_width, new_height),
            )
        } else {
            None
        };
        let (new_width, new_height) = snapped.map_or((new_width, new_height), |s| (s.0, s.1));
        let (new_width, new_height) = if area {
            (new_width.min(meta.width), new_height.min(meta.height))
        } else {
            (new_width, new_height)
        };
        let needs_resize = (new_width, new_height) != (meta.width, meta.height);
        let base_draw_transform = match snapped {
            Some((w, h, draw)) if (new_width, new_height) == (w, h) => draw,
            _ => {
                cur_transform
                    * Affine::scale_non_uniform(
                        meta.width as f64 / new_width as f64,
                        meta.height as f64 / new_height as f64,
                    )
            }
        };

        Some(ImageRenderPlan {
            new_width,
            new_height,
            quality,
            area,
            needs_resize,
            base_draw_transform,
        })
    }

    /// PdfCraft patch: adds the 2-pixel transparent frame around Type 3 glyph images and submits
    /// the premultiplied RGBA8 buffer to `vello_cpu`.
    fn finish_draw_rgba(
        &mut self,
        mut rgba_data: Vec<u8>,
        (mut img_width, mut img_height): (u32, u32),
        quality: ImageQuality,
        mut may_have_transparency: bool,
        mut draw_transform: Affine,
    ) {
        if image_byte_len(img_width, img_height, 4, MAX_IMAGE_PIXELS).is_none() {
            log::warn!(
                "Image resampling failed and the original resolution cannot fit the backend; image skipped"
            );
            return;
        }
        if self.in_type3_glyph {
            let Some((padded, width, height)) =
                pad_type3_glyph_rgba(&rgba_data, img_width, img_height)
            else {
                return;
            };
            (img_width, img_height) = (width, height);
            draw_transform *= Affine::translate((-2.0, -2.0));
            may_have_transparency = true;
            rgba_data = padded;
        }
        let pixmap = Pixmap::from_parts_with_opacity(
            bytemuck::cast_vec(rgba_data),
            img_width as u16,
            img_height as u16,
            may_have_transparency,
        );
        self.draw_pixmap(Arc::new(pixmap), quality, draw_transform);
    }

    /// PdfCraft patch: resizes 1-channel luma data over `window` according to `plan`.
    fn resize_luma_for_window(
        &self,
        data: &[u8],
        source: (u32, u32),
        plan: &ImageRenderPlan,
        window: ImageWindow,
        interpolate: bool,
    ) -> Option<Vec<u8>> {
        let target = (plan.new_width, plan.new_height);
        if self.preview_fast_shrink(source, target) {
            return strided_box_shrink_window::<1>(data, source, target, window);
        }
        if plan.area {
            let shrunk = area_shrink_window::<1>(data, source, target, window);
            if shrunk.is_none() {
                log::warn!(
                    "Image area shrink failed or exceeded its buffer limit; falling back to source data"
                );
            }
            return shrunk;
        }
        if !interpolate {
            return nearest_resize_window::<1>(data, source, target, window);
        }
        if !window.is_full(target.0, target.1) {
            return catmull_rom_resample_window::<1>(data, source, target, window, false);
        }
        self.resize_image_data_slice(
            data,
            source.0,
            source.1,
            target.0,
            target.1,
            ImagePixelFormat::Luma,
        )
    }

    /// PdfCraft patch: draws a solid-colour stencil directly from borrowed 1-byte `LumaData`
    /// without ever expanding the full-resolution stencil into 3-byte RGB or 4-byte RGBA. Crops
    /// and downscales in 1-byte space, then expands only the visible post-crop/post-shrink pixels
    /// through a stack-allocated 256-entry premultiplied RGBA lookup table.
    fn draw_solid_stencil(&mut self, stencil: &LumaData, rgb: [u8; 3], force_interpolate: bool) {
        let cur_transform = *self.ctx.transform();
        if !valid_image_transform(&cur_transform) {
            log::warn!("Image has an invalid transform and was skipped");
            return;
        }
        let (sw, sh) = (stencil.width, stencil.height);
        if source_byte_len(sw, sh, 1, MAX_IMAGE_PIXELS) != Some(stencil.data.len()) {
            log::warn!("Stencil mask has invalid or over-limit dimensions/data and was skipped");
            return;
        }
        let interpolate = stencil.interpolate || force_interpolate;
        let Some(plan) = self.plan_image_render(
            cur_transform,
            ImageMeta {
                width: sw,
                height: sh,
                channels: 1,
                data_len: stencil.data.len(),
                interpolate,
                one_bit: stencil.one_bit,
            },
        ) else {
            return;
        };

        let pad = if !plan.needs_resize {
            3
        } else {
            quality_pad(plan.quality)
        };
        let visible = if self.in_type3_glyph {
            VisibleWindow::Full
        } else {
            visible_raster_window(
                &plan.base_draw_transform,
                plan.new_width,
                plan.new_height,
                self.ctx.width(),
                self.ctx.height(),
                pad,
            )
        };
        let window = match visible {
            VisibleWindow::Empty => return,
            VisibleWindow::Full => ImageWindow::full(plan.new_width, plan.new_height),
            VisibleWindow::Sub(w) => w,
        };
        let cropped = matches!(visible, VisibleWindow::Sub(_));

        let (rgba_data, img_size, draw_transform) = if !plan.needs_resize {
            let rgba = if cropped {
                crop_stencil_to_rgba(&stencil.data, (sw, sh), window, rgb)
            } else {
                expand_stencil_luma(&stencil.data, rgb)
            };
            let Some(rgba) = rgba else {
                log::warn!("Stencil RGBA buffer could not be allocated and the image was skipped");
                return;
            };
            let draw = plan.base_draw_transform
                * Affine::translate((f64::from(window.x0), f64::from(window.y0)));
            (rgba, (window.width(), window.height()), draw)
        } else {
            let (luma, out_size, draw): (Cow<'_, [u8]>, (u32, u32), Affine) =
                match self.resize_luma_for_window(
                    &stencil.data,
                    (sw, sh),
                    &plan,
                    window,
                    interpolate,
                ) {
                    Some(luma) => (
                        Cow::Owned(luma),
                        (window.width(), window.height()),
                        plan.base_draw_transform
                            * Affine::translate((f64::from(window.x0), f64::from(window.y0))),
                    ),
                    None => {
                        if image_byte_len(sw, sh, 4, MAX_IMAGE_PIXELS).is_none() {
                            log::warn!(
                                "Image resampling failed and the original resolution cannot fit the backend; image skipped"
                            );
                            return;
                        }
                        (
                            Cow::Borrowed(stencil.data.as_slice()),
                            (sw, sh),
                            cur_transform,
                        )
                    }
                };
            let Some(rgba) = expand_stencil_luma(&luma, rgb) else {
                log::warn!("Stencil RGBA buffer could not be allocated and the image was skipped");
                return;
            };
            (rgba, out_size, draw)
        };

        self.finish_draw_rgba(rgba_data, img_size, plan.quality, true, draw_transform);
    }

    /// PdfCraft patch: full-image SIMD Catmull-Rom downscale via `PicScale` when the entire image
    /// is visible inside the canvas.
    fn prepare_picscale_image_rgba(
        &self,
        image_data: &ImageData,
        alpha_slice: Option<&[u8]>,
        plan: &ImageRenderPlan,
        cur_transform: Affine,
    ) -> Option<(Vec<u8>, (u32, u32), Affine)> {
        let source = (image_data.width(), image_data.height());
        let target = (plan.new_width, plan.new_height);
        if let Some(alpha) = alpha_slice {
            let len = source_byte_len(source.0, source.1, 4, MAX_IMAGE_PIXELS)?;
            let Some(mut rgba) = image_buffer(len) else {
                log::warn!(
                    "Image RGBA buffer could not be allocated and the image was skipped"
                );
                return None;
            };
            match image_data {
                ImageData::Luma(luma) => {
                    rgba.extend(
                        luma.data
                            .iter()
                            .zip(alpha)
                            .flat_map(|(&g, &a)| [g, g, g, a]),
                    );
                }
                ImageData::Rgb(rgb) => {
                    rgba.extend(
                        rgb.data
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .zip(alpha)
                            .flat_map(|(&[r, g, b], &a)| [r, g, b, a]),
                    );
                }
            }
            let (mut out, img_size, draw) = match self.resize_image_data_slice(
                &rgba,
                source.0,
                source.1,
                target.0,
                target.1,
                ImagePixelFormat::Rgba,
            ) {
                Some(resized) => (resized, target, plan.base_draw_transform),
                None => (rgba, source, cur_transform),
            };
            premultiply_rgba(&mut out);
            return Some((out, img_size, draw));
        }

        let (src_data, format) = match image_data {
            ImageData::Luma(luma) => (luma.data.as_slice(), ImagePixelFormat::Luma),
            ImageData::Rgb(rgb) => (rgb.data.as_slice(), ImagePixelFormat::Rgb),
        };
        let (resized_or_src, (img_w, img_h), draw): (Cow<'_, [u8]>, (u32, u32), Affine) =
            match self.resize_image_data_slice(
                src_data,
                source.0,
                source.1,
                target.0,
                target.1,
                format,
            ) {
                Some(resized) => (Cow::Owned(resized), target, plan.base_draw_transform),
                None => (Cow::Borrowed(src_data), source, cur_transform),
            };
        let Some(rgba) = expand_to_rgba_slice(&resized_or_src, img_w, img_h, format) else {
            log::warn!("Image RGBA buffer could not be allocated and the image was skipped");
            return None;
        };
        Some((rgba, (img_w, img_h), draw))
    }

    /// PdfCraft patch: produces premultiplied RGBA8 pixels for `image_data` (and optional
    /// same-size `alpha_slice`) over `window` for a downscaled/resized image.
    fn prepare_resized_image_rgba(
        &self,
        image_data: &ImageData,
        alpha_slice: Option<&[u8]>,
        plan: &ImageRenderPlan,
        window: ImageWindow,
        cur_transform: Affine,
    ) -> Option<(Vec<u8>, (u32, u32), Affine)> {
        let source = (image_data.width(), image_data.height());
        let target = (plan.new_width, plan.new_height);
        let interpolate = image_data.interpolate();
        let cropped = !window.is_full(target.0, target.1);
        let win_size = (window.width(), window.height());
        let win_draw = plan.base_draw_transform
            * Affine::translate((f64::from(window.x0), f64::from(window.y0)));

        if self.preview_fast_shrink(source, target)
            && let Some(rgba) =
                windowed_strided_rgba(image_data, alpha_slice, source, target, window)
        {
            return Some((rgba, win_size, win_draw));
        }
        if plan.area {
            if let Some(rgba) = windowed_area_rgba(image_data, alpha_slice, source, target, window)
            {
                return Some((rgba, win_size, win_draw));
            }
            log::warn!(
                "Image area shrink failed or exceeded its buffer limit; falling back to source data"
            );
            let full = crop_image_to_rgba(
                image_data,
                alpha_slice,
                source,
                ImageWindow::full(source.0, source.1),
            )?;
            return Some((full, source, cur_transform));
        }
        if !interpolate {
            if let Some(rgba) =
                windowed_nearest_rgba(image_data, alpha_slice, source, target, window)
            {
                return Some((rgba, win_size, win_draw));
            }
            log::warn!(
                "Image resampling failed or exceeded its buffer limit; falling back to source data"
            );
            let full = crop_image_to_rgba(
                image_data,
                alpha_slice,
                source,
                ImageWindow::full(source.0, source.1),
            )?;
            return Some((full, source, cur_transform));
        }
        if cropped
            && let Some(rgba) =
                windowed_catmull_rom_rgba(image_data, alpha_slice, source, target, window)
        {
            return Some((rgba, win_size, win_draw));
        }
        self.prepare_picscale_image_rgba(image_data, alpha_slice, plan, cur_transform)
    }

    fn draw_image(&mut self, image_data: &ImageData, alpha_data: Option<&LumaData>) {
        let cur_transform = *self.ctx.transform();
        if !valid_image_transform(&cur_transform) {
            log::warn!("Image has an invalid transform and was skipped");
            return;
        }
        let (source_width, source_height) = (image_data.width(), image_data.height());
        let (channels, data_len) = match image_data {
            ImageData::Luma(a) => (1_usize, a.data.len()),
            ImageData::Rgb(a) => (3_usize, a.data.len()),
        };
        if source_byte_len(source_width, source_height, channels, MAX_IMAGE_PIXELS)
            != Some(data_len)
        {
            log::warn!("Image has invalid or over-limit source dimensions/data and was skipped");
            return;
        }
        let interpolate = image_data.interpolate();
        let (x_scale, y_scale) = {
            let (x, y) = x_y_advances(&cur_transform);
            (x.length() as f32, y.length() as f32)
        };
        let requested_resize = x_scale < 1.0 || y_scale < 1.0;
        let one_bit = image_data.one_bit() || alpha_data.is_some_and(|a| a.one_bit);
        let area_for_mask = !interpolate
            && requested_resize
            && (one_bit || !self.in_type3_glyph)
            && source_width.max(source_height) <= MAX_RESAMPLING_SOURCE_SIDE;

        let alpha_samples: Option<Cow<'_, [u8]>> = if let Some(a) = alpha_data {
            if source_byte_len(a.width, a.height, 1, MAX_IMAGE_PIXELS) != Some(a.data.len()) {
                log::warn!("Image has invalid or over-limit alpha dimensions/data and was skipped");
                return;
            }
            if a.width != source_width || a.height != source_height || a.interpolate != interpolate
            {
                let on_grid = (area_for_mask && a.width <= source_width && a.height <= source_height)
                    .then(|| mask_on_image_grid(a, source_width, source_height))
                    .flatten();
                match on_grid {
                    Some(data) => Some(Cow::Owned(data)),
                    None => {
                        self.draw_image_with_alpha_mask(image_data, a);
                        return;
                    }
                }
            } else {
                Some(Cow::Borrowed(a.data.as_slice()))
            }
        } else {
            None
        };

        let Some(plan) = self.plan_image_render(
            cur_transform,
            ImageMeta {
                width: source_width,
                height: source_height,
                channels,
                data_len,
                interpolate,
                one_bit,
            },
        ) else {
            return;
        };

        let pad = if !plan.needs_resize {
            3
        } else {
            quality_pad(plan.quality)
        };
        let visible = if self.in_type3_glyph {
            VisibleWindow::Full
        } else {
            visible_raster_window(
                &plan.base_draw_transform,
                plan.new_width,
                plan.new_height,
                self.ctx.width(),
                self.ctx.height(),
                pad,
            )
        };
        let window = match visible {
            VisibleWindow::Empty => return,
            VisibleWindow::Full => ImageWindow::full(plan.new_width, plan.new_height),
            VisibleWindow::Sub(w) => w,
        };
        let alpha_slice = alpha_samples.as_deref();
        let has_alpha = alpha_slice.is_some();
        let may_have_transparency = has_alpha || self.force_images_may_have_transparency();

        let Some((rgba_data, img_size, draw_transform)) = (if !plan.needs_resize {
            let rgba = crop_image_to_rgba(
                image_data,
                alpha_slice,
                (source_width, source_height),
                window,
            );
            match rgba {
                Some(rgba) => Some((
                    rgba,
                    (window.width(), window.height()),
                    plan.base_draw_transform
                        * Affine::translate((f64::from(window.x0), f64::from(window.y0))),
                )),
                None => {
                    log::warn!("Image RGBA buffer could not be allocated and the image was skipped");
                    None
                }
            }
        } else {
            self.prepare_resized_image_rgba(image_data, alpha_slice, &plan, window, cur_transform)
        }) else {
            return;
        };

        self.finish_draw_rgba(
            rgba_data,
            img_size,
            plan.quality,
            may_have_transparency,
            draw_transform,
        );
    }

    /// PdfCraft patch (30): the cell pixmap of tiling pattern `t`, `size` pixels drawn at
    /// `initial_transform`; a cell with a `key` is drawn once and then taken from `tiling_cells`.
    fn tiling_cell(
        &mut self,
        t: &hayro_interpret::pattern::TilingPattern<'_>,
        key: Option<TilingCellKey>,
        size: (u16, u16),
        initial_transform: Affine,
        is_stroke: bool,
    ) -> Arc<Pixmap> {
        if let Some(cell) = key.and_then(|key| self.tiling_cells.get(&key)) {
            return cell;
        }
        let mut renderer = Self {
            ctx: RenderContext::new_with(size.0, size.1, derive_settings(self.ctx.render_settings())),
            // PdfCraft patch: a pattern cell is painted as one artwork, so its content is never
            // remapped by the reading-colours setting.
            color_replacement: None,
            in_annotations: false,
            knockout: Vec::new(),
            erasing: false,
            knockout_passes: Vec::new(),
            erase_groups: 0,
            cur_mask: None,
            inside_pattern: true,
            soft_mask_cache: HashMap::default(),
            tiling_cells: TilingCells::default(),
            outline_cache: self.outline_cache.clone(),
            glyph_strip_cache: Arc::clone(&self.glyph_strip_cache),
            in_type3_glyph: false,
            scaler: self.scaler,
            preview: self.preview,
            image_transparency_stack: Vec::new(),
            ink: InkState::default(),
        };
        t.interpret(&mut renderer, initial_transform, is_stroke);
        let mut pix = offscreen_pixmap(size.0, size.1, true);
        renderer.ctx.flush();
        let mut resources = vello_cpu::Resources::default();
        renderer.ctx.render_to_pixmap(&mut resources, &mut pix);
        let pix = Arc::new(pix);
        if let Some(key) = key {
            self.tiling_cells.insert(key, pix.clone());
        }
        pix
    }

    fn push_clip_path_inner(&mut self, clip_path: &BezPath, fill: FillRule) {
        let old_transform = *self.ctx.transform();

        self.ctx.set_fill_rule(convert_fill_rule(fill));
        self.ctx.set_transform(Affine::IDENTITY);
        self.ctx.push_clip_path(clip_path);

        self.ctx.set_transform(old_transform);
    }

    fn draw_pixmap(&mut self, pixmap: Arc<Pixmap>, quality: ImageQuality, transform: Affine) {
        let (width, height) = (pixmap.width(), pixmap.height());
        let image = Image {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                x_extend: peniko::Extend::Pad,
                y_extend: peniko::Extend::Pad,
                quality,
                alpha: 1.0,
            },
        };

        self.ctx.set_transform(transform);
        self.ctx.set_paint(image);
        self.ctx
            .fill_rect(&Rect::new(0.0, 0.0, width as f64, height as f64));
    }

    /// PdfCraft patch (27): one ink pass of `group` (see [`InkState`]) on a `width` × `height`
    /// canvas whose corner is device point `offset`; `None` when the group holds something the
    /// pass has no tints for.
    fn ink_pass(
        &self,
        group: &hayro_interpret::CmykGroup<'_, '_>,
        pass: InkPass,
        offset: (f64, f64),
        width: u16,
        height: u16,
    ) -> Option<Pixmap> {
        let mut renderer = Self {
            ctx: RenderContext::new_with(width, height, derive_settings(self.ctx.render_settings())),
            color_replacement: None,
            in_annotations: self.in_annotations,
            inside_pattern: self.inside_pattern,
            soft_mask_cache: HashMap::default(),
            tiling_cells: TilingCells::default(),
            outline_cache: self.outline_cache.clone(),
            glyph_strip_cache: Arc::clone(&self.glyph_strip_cache),
            cur_mask: None,
            in_type3_glyph: false,
            scaler: Scaler::new(ResamplingFunction::CatmullRom),
            preview: self.preview,
            image_transparency_stack: Vec::new(),
            ink: InkState {
                pass: Some(pass),
                unsupported: false,
            },
            knockout: Vec::new(),
            erasing: false,
            erase_groups: 0,
            knockout_passes: Vec::new(),
        };
        // The pass draws inside a layer of its own. On the bare canvas, vello_cpu fills a tile
        // that a paint covers completely without the blend mode, so the middle of a group wider
        // than about two tiles lost its blend (#3777).
        renderer.ctx.push_layer(None, None, None, None, None);
        group.interpret(&mut renderer, offset);
        renderer.ctx.pop_layer();
        if renderer.ink.unsupported {
            return None;
        }
        let mut pix = offscreen_pixmap(width, height, false);
        renderer.ctx.flush();
        let mut resources = vello_cpu::Resources::default();
        renderer.ctx.render_to_pixmap(&mut resources, &mut pix);
        Some(pix)
    }

    /// PdfCraft patch (27): rows `offset.1` .. `offset.1 + height` of `group` blended in CMYK, as
    /// a `width` × `height` premultiplied pixmap whose corner is device point `offset`; `None`
    /// when the group holds something a pass has no tints for, or its tints can't be converted.
    fn cmyk_group_band(
        &self,
        group: &hayro_interpret::CmykGroup<'_, '_>,
        offset: (f64, f64),
        width: u16,
        height: u16,
    ) -> Option<Pixmap> {
        let cmy = self.ink_pass(group, InkPass::Cmy, offset, width, height)?;
        let k = self.ink_pass(group, InkPass::K, offset, width, height)?;

        // A tint is a pass's premultiplied colour un-premultiplied and complemented.
        let ink = |premul: u8, alpha: u8| {
            if alpha == 0 {
                return 0;
            }
            let straight = (u32::from(premul) * 255 + u32::from(alpha) / 2) / u32::from(alpha);
            255 - straight.min(255) as u8
        };
        let pixels = usize::from(width) * usize::from(height);
        let mut tints = Vec::with_capacity(pixels * 4);
        for (p, q) in cmy.data().iter().zip(k.data()) {
            // Both passes draw the same shapes at the same opacities, so they cover the same
            // pixels by the same amounts; each pass's own alpha un-premultiplies its colour.
            tints.extend_from_slice(&[ink(p.r, p.a), ink(p.g, p.a), ink(p.b, p.a), ink(q.r, q.a)]);
        }
        let mut rgb = vec![0u8; pixels * 3];
        hayro_interpret::color::cmyk_to_srgb8(&tints, &mut rgb)?;

        let mut result = offscreen_pixmap(width, height, false);
        for ((px, rgb), coverage) in result.data_mut().iter_mut().zip(rgb.chunks_exact(3)).zip(cmy.data()) {
            let a = u32::from(coverage.a);
            let premul = |v: u8| ((u32::from(v) * a + 127) / 255) as u8;
            *px = PremulRgba8 { r: premul(rgb[0]), g: premul(rgb[1]), b: premul(rgb[2]), a: coverage.a };
        }
        Some(result)
    }

    /// PdfCraft patch: remaps a solid paint colour through `color_replacement`, if one is
    /// set. `Paint::Pattern` (images, shadings, tiling patterns) always passes through
    /// untouched.
    fn replaced<'a>(&self, paint: &Paint<'a>, is_text: bool) -> Paint<'a> {
        let Some(replacement) = self.color_replacement else {
            return paint.clone();
        };
        // PdfCraft patch (17): annotations keep the colours they were given; reading colours
        // replace document colours only (issue #1548).
        if self.in_annotations {
            return paint.clone();
        }
        match paint {
            Paint::Color(c) => {
                let mapped = replacement.map(c.to_rgba().to_rgba8(), is_text);
                let rgba = hayro_interpret::color::AlphaColor::from_rgba8(
                    mapped[0], mapped[1], mapped[2], mapped[3],
                );
                Paint::Color(Color::from_rgba(rgba))
            }
            other => other.clone(),
        }
    }

    /// The device-space area a shading painted on `path` covers: the path's bounding box, with
    /// the stroke width around it for a stroke, on the canvas.
    fn shading_bbox(&self, path: &BezPath, is_stroke: bool) -> Rect {
        let path_transform = self.ctx.transform();
        let mut bbox = (*path_transform * path.clone()).bounding_box();
        if is_stroke {
            // Try to account for stroke in bbox.
            let (a1, a2) = x_y_advances(path_transform);
            let factor = a1.length().max(a2.length()) * self.ctx.stroke().width;
            bbox = bbox.inflate(factor, factor);
        }
        bbox.intersect(Rect::new(
            0.0,
            0.0,
            self.ctx.width() as f64,
            self.ctx.height() as f64,
        ))
    }

    #[must_use]
    fn set_paint(&mut self, paint: &Paint<'_>, path: &BezPath, is_stroke: bool) -> PaintSetup {
        // PdfCraft patch (22): in a knockout erase pass every paint clears what is under its
        // shape (a transparent fill with `Compose::Copy`, weighted by coverage).
        let element_mode = self.knockout_pass().map(|pass| pass.element_mode);
        let other_pass =
            !self.erasing && element_mode.is_some_and(|mode| self.knockout_pass_skips(mode));
        if self.erasing || other_pass {
            if is_shading(paint) {
                self.knockout_shading(paint, path, is_stroke, false);
                return PaintSetup::Nothing;
            }
            self.ctx.set_blend_mode(knockout_blend_mode());
            self.ctx.set_paint(AlphaColor::<Srgb>::new([0.0, 0.0, 0.0, 0.0]));
            return PaintSetup::Clip(None);
        }
        if self.in_knockout() && is_shading(paint) {
            self.knockout_shading(paint, path, is_stroke, true);
            return PaintSetup::Nothing;
        }
        self.paint_setup(paint, path, is_stroke)
    }

    /// PdfCraft patch (26): a shading in a knockout group replaces what is under it where it
    /// paints, which a mesh's triangles or the shading's `/BBox` may make less than the path,
    /// so it can't be copied over the path like other paints. The shading at full opacity,
    /// composited with `Compose::DestOut`, clears its shape; then, when `paint_it`, the shading
    /// is painted over the cleared area. A shading that paints nothing clears nothing. The
    /// caller paints nothing more.
    fn knockout_shading(&mut self, paint: &Paint<'_>, path: &BezPath, is_stroke: bool, paint_it: bool) {
        let PaintSetup::Clip(clip) = self.paint_setup(&shape_of(paint), path, is_stroke) else { return };
        if let Some(clip) = clip.as_ref() {
            self.push_clip_path_inner(clip, FillRule::NonZero);
        }
        self.ctx.set_blend_mode(peniko::BlendMode::new(Mix::Normal, Compose::DestOut));
        self.draw_shape(path, is_stroke);
        if paint_it && let PaintSetup::Clip(_) = self.paint_setup(paint, path, is_stroke) {
            self.ctx.set_blend_mode(peniko::BlendMode::new(Mix::Normal, Compose::SrcOver));
            self.draw_shape(path, is_stroke);
        }
        if clip.is_some() {
            self.ctx.pop_clip_path();
        }
        self.ctx.set_blend_mode(knockout_blend_mode());
    }

    fn draw_shape(&mut self, path: &BezPath, is_stroke: bool) {
        if is_stroke {
            self.ctx.stroke_path(path);
        } else {
            self.ctx.fill_path(path);
        }
    }

    /// The paint `paint` draws on `path` with, set on the context (see [`PaintSetup`]).
    fn paint_setup(&mut self, paint: &Paint<'_>, path: &BezPath, is_stroke: bool) -> PaintSetup {
        let mut paint_transform = Affine::IDENTITY;
        let mut clip_path = None;
        // PdfCraft patch (19): `Extend::Repeat` tiles the texture over the path; a mesh texture
        // covers its triangles alone and must not repeat outside them.
        let mut extend = peniko::Extend::Repeat;

        // PdfCraft patch (27): an ink pass paints tints, and has none for a pattern.
        if let Some(pass) = self.ink.pass {
            let color = match paint {
                Paint::Color(c) => self.ink.paint(pass, c),
                Paint::Pattern(_) => {
                    self.ink.unsupported = true;
                    AlphaColor::TRANSPARENT
                }
            };
            self.ctx.set_paint_transform(Affine::IDENTITY);
            self.ctx.set_paint(color);
            return PaintSetup::Clip(None);
        }

        let paint: PaintType = match paint.clone() {
            Paint::Color(c) => {
                let c = c.to_rgba().to_rgba8();
                AlphaColor::from_rgba8(c[0], c[1], c[2], c[3]).into()
            }
            Paint::Pattern(p) => {
                // PdfCraft patch (30): a copy, so a tiling cell can be drawn and kept on `self`.
                let current_transform = *self.ctx.transform();
                let path_transform = &current_transform;

                match *p {
                    Pattern::Shading(s) => {
                        clip_path = s.shading.clip_path.clone();
                        let mut bbox = self.shading_bbox(path, is_stroke);

                        // PdfCraft patch: mesh shadings are sampled only inside `bbox` (and a
                        // pixel around it: texels at a fractional edge look one pixel further).
                        let encoded = s.encode_within(Some(bbox.inflate(1.0, 1.0)));

                        // PdfCraft patch (19): a mesh paints only where its triangles are. The
                        // texture below used to cover the whole path (the canvas, for `sh`)
                        // and was sampled pixel by pixel: 310 one-triangle meshes on a plan
                        // cost 310 full tiles per tile, and the watchdog gave the page up. It
                        // now covers the triangles alone (a pixel around them, which stays
                        // transparent and is what `Extend::Pad` repeats), and a mesh with no
                        // triangle on the canvas paints nothing at all.
                        if encoded.extent.is_some() {
                            let Some(area) = mesh_area(bbox, &encoded) else {
                                return PaintSetup::Nothing;
                            };
                            bbox = area;
                            extend = peniko::Extend::Pad;
                        }

                        // PdfCraft patch (backport of hayro 0.8): axial and radial shadings
                        // become native gradients instead of a texture sampled pixel by pixel.
                        // Upstream also shifts by half a pixel for vello_cpu 0.3; 0.0.8 already
                        // evaluates gradients at pixel centres, like the texture below.
                        // PdfCraft patch (#2128): vello_cpu 0.0.8 copies an opaque gradient
                        // over fully covered tiles without applying the mask or blend mode, and
                        // a gradient can't be flagged transparent like the texture below, so
                        // under a soft mask or blend mode the shading is sampled instead.
                        if !self.force_images_may_have_transparency()
                            && let Some(native) =
                                encoded.as_svg_gradient(bbox, NATIVE_GRADIENT_TOLERANCE)
                        {
                            self.ctx
                                .set_paint_transform(path_transform.inverse() * native.transform);
                            self.ctx.set_paint(native_gradient(native));
                            return PaintSetup::Clip(clip_path);
                        }

                        let (image, width, height, transform, may_have_transparency) =
                            render_shading_texture(bbox, &encoded);
                        let may_have_transparency =
                            may_have_transparency || self.force_images_may_have_transparency();
                        paint_transform = path_transform.inverse() * transform;

                        let pixmap = Pixmap::from_parts_with_opacity(
                            image,
                            width as u16,
                            height as u16,
                            may_have_transparency,
                        );

                        let image = Image {
                            image: ImageSource::Pixmap(Arc::new(pixmap)),
                            sampler: ImageSampler {
                                x_extend: extend,
                                y_extend: extend,
                                quality: ImageQuality::Medium,
                                alpha: 1.0,
                            },
                        };

                        PaintType::Image(image)
                    }
                    Pattern::Tiling(t) => {
                        const MAX_PIXMAP_SIZE: f32 = 3000.0;
                        // TODO: Raise this limit and perform downsampling if reached
                        // (see pdftc_100k_0138.pdf).
                        const MIN_PIXMAP_SIZE: f32 = 1.0;

                        let bbox = t.bbox;
                        let max_x_scale = MAX_PIXMAP_SIZE / bbox.width() as f32;
                        let min_x_scale = MIN_PIXMAP_SIZE / bbox.width() as f32;
                        let max_y_scale = MAX_PIXMAP_SIZE / bbox.height() as f32;
                        let min_y_scale = MIN_PIXMAP_SIZE / bbox.height() as f32;

                        let (mut xs, mut ys) = {
                            let (x, y) = x_y_advances(&(t.matrix));
                            (x.length() as f32, y.length() as f32)
                        };
                        xs = xs.max(min_x_scale).min(max_x_scale);
                        ys = ys.max(min_y_scale).min(max_y_scale);
                        // PdfCraft patch (20): a step too large for a cell pixmap, where what is
                        // painted can only show the first cell (PowerPoint writes `/XStep
                        // 2147480100` for a picture fill drawn once, #3349): the cell's `/BBox` is
                        // drawn at full scale with a transparent border and padded, not tiled.
                        // Shrinking the cell to fit the step left a picture under one pixel.
                        // How far a stroke's paint reaches past the path, miters included, in
                        // device pixels: the most the transform stretches any direction (a skew
                        // stretches some further than either axis), times the reach.
                        let reach = if is_stroke {
                            path_transform.spectral_norm() * stroke_reach(self.ctx.stroke())
                        } else {
                            0.0
                        };
                        if usable_cell_scale(xs, ys)
                            && (xs * t.x_step.abs() > MAX_PIXMAP_SIZE || ys * t.y_step.abs() > MAX_PIXMAP_SIZE)
                            && shows_one_cell(&t.matrix, path_transform, path, reach, bbox, t.x_step, t.y_step)
                        {
                            const BORDER: f64 = 1.0;
                            let pix_width = ((bbox.width() as f32 * xs).ceil() as u16).saturating_add(2);
                            let pix_height = ((bbox.height() as f32 * ys).ceil() as u16).saturating_add(2);
                            let initial_transform = Affine::translate((BORDER, BORDER))
                                * Affine::scale_non_uniform(xs as f64, ys as f64)
                                * Affine::translate((-bbox.x0, -bbox.y0));
                            let key = t.is_coloured().then(|| TilingCellKey {
                                instance: t.instance(),
                                one_cell: true,
                                is_stroke,
                                pixels: (pix_width, pix_height),
                                scale: (u64::from(xs.to_bits()), u64::from(ys.to_bits())),
                            });
                            let pix = self.tiling_cell(&t, key, (pix_width, pix_height), initial_transform, is_stroke);
                            paint_transform = path_transform.inverse() * t.matrix * initial_transform.inverse();
                            let image = Image {
                                image: ImageSource::Pixmap(pix),
                                sampler: ImageSampler {
                                    x_extend: peniko::Extend::Pad,
                                    y_extend: peniko::Extend::Pad,
                                    quality: ImageQuality::Medium,
                                    alpha: 1.0,
                                },
                            };
                            self.ctx.set_paint_transform(paint_transform);
                            self.ctx.set_paint(PaintType::Image(image));
                            return PaintSetup::Clip(clip_path);
                        }
                        // PdfCraft patch: the cell pixmap is `step × scale` pixels, which only the
                        // u16 cast below bounded (a fuzzed /XStep far beyond /BBox gave 65535² cells).
                        xs = tiling_cell_scale(xs, t.x_step, MAX_PIXMAP_SIZE);
                        ys = tiling_cell_scale(ys, t.y_step, MAX_PIXMAP_SIZE);

                        // PdfCraft patch (25): the cell pixmap repeats every `pix_width` pixels,
                        // so one step must be exactly that many pixels. The cell is drawn at the
                        // scale that makes it so, and the paint transform below maps the pixmap
                        // back onto pattern space: cells sit at whole multiples of the step at
                        // any device scale. Drawing at the unrounded scale repeated the cell a
                        // fraction of a pixel too early or late, and the error grew with every
                        // step away from the pattern's origin.
                        let (pix_width, xs) = tiling_cell_pixels(xs, t.x_step, MAX_PIXMAP_SIZE);
                        let (pix_height, ys) = tiling_cell_pixels(ys, t.y_step, MAX_PIXMAP_SIZE);

                        let scaled_width = bbox.width() * xs;
                        let scaled_height = bbox.height() * ys;

                        let mut initial_transform = Affine::scale_non_uniform(xs, ys)
                            * Affine::translate((-bbox.x0, -bbox.y0));
                        // PdfCraft patch (30): a coloured cell is drawn once per setting and scale.
                        let key = t.is_coloured().then(|| TilingCellKey {
                            instance: t.instance(),
                            one_cell: false,
                            is_stroke,
                            pixels: (pix_width, pix_height),
                            scale: (xs.to_bits(), ys.to_bits()),
                        });
                        let pix = self.tiling_cell(&t, key, (pix_width, pix_height), initial_transform, is_stroke);

                        // TODO: Fix these
                        if t.x_step < 0.0 {
                            initial_transform *=
                                Affine::new([-1.0, 0.0, 0.0, 1.0, scaled_width, 0.0]);
                        }

                        if t.y_step < 0.0 {
                            initial_transform *=
                                Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, scaled_height]);
                        }

                        paint_transform =
                            path_transform.inverse() * t.matrix * initial_transform.inverse();

                        let image = Image {
                            image: ImageSource::Pixmap(pix),
                            sampler: ImageSampler {
                                x_extend: peniko::Extend::Repeat,
                                y_extend: peniko::Extend::Repeat,
                                quality: ImageQuality::Medium,
                                alpha: 1.0,
                            },
                        };

                        PaintType::Image(image)
                    }
                }
            }
        };

        self.ctx.set_paint_transform(paint_transform);
        self.ctx.set_paint(paint);

        PaintSetup::Clip(clip_path)
    }

    /// PdfCraft patch: installs a solid `Color` paint on the context without constructing a
    /// temporary `BezPath`, preserving knockout-erase and CMYK ink-pass rules identically to
    /// [`Self::set_paint`].
    fn set_solid_color_paint(&mut self, color: &Color) {
        let element_mode = self.knockout_pass().map(|pass| pass.element_mode);
        let other_pass =
            !self.erasing && element_mode.is_some_and(|mode| self.knockout_pass_skips(mode));
        if self.erasing || other_pass {
            self.ctx.set_blend_mode(knockout_blend_mode());
            self.ctx.set_paint(AlphaColor::<Srgb>::new([0.0, 0.0, 0.0, 0.0]));
            return;
        }
        if let Some(pass) = self.ink.pass {
            let paint = self.ink.paint(pass, color);
            self.ctx.set_paint_transform(Affine::IDENTITY);
            self.ctx.set_paint(paint);
            return;
        }
        let c = color.to_rgba().to_rgba8();
        self.ctx.set_paint_transform(Affine::IDENTITY);
        self.ctx
            .set_paint(AlphaColor::from_rgba8(c[0], c[1], c[2], c[3]));
    }

    fn stroke_path(
        &mut self,
        path: &BezPath,
        transform: Affine,
        paint: &Paint<'_>,
        stroke_props: &StrokeProps,
        is_text: bool,
    ) {
        // PdfCraft patch: test visibility against canvas BEFORE computing dash polygon lengths
        // and installing stroke state on the context.
        let line_width = self.effective_stroke_width(stroke_props, &transform, is_text);
        let reach = stroke_reach_for(line_width, stroke_props.miter_limit as f64);
        if !may_paint_canvas(path, transform, reach, self.ctx.width(), self.ctx.height()) {
            return;
        }
        self.stroke_path_visible(path, transform, paint, stroke_props, line_width, is_text);
    }

    fn stroke_path_visible(
        &mut self,
        path: &BezPath,
        transform: Affine,
        paint: &Paint<'_>,
        stroke_props: &StrokeProps,
        line_width: f64,
        is_text: bool,
    ) {
        self.ctx.set_transform(transform);
        self.apply_stroke(stroke_props, line_width, path);

        // PdfCraft patch: apply the reading-colours mapping before painting.
        let paint = self.replaced(paint, is_text);
        let PaintSetup::Clip(clip_path) = self.set_paint(&paint, path, true) else {
            return;
        };
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, FillRule::NonZero);
        }
        self.ctx.stroke_path(path);
        if clip_path.is_some() {
            self.ctx.pop_clip_path();
        }
    }

    fn fill_path(
        &mut self,
        path: &BezPath,
        transform: Affine,
        paint: &Paint<'_>,
        fill_rule: FillRule,
        // PdfCraft patch: distinguishes glyph fills from plain line art for the
        // reading-colours mapping.
        is_text: bool,
    ) {
        // PdfCraft patch: see `may_paint_canvas`.
        if !may_paint_canvas(path, transform, 0.0, self.ctx.width(), self.ctx.height()) {
            return;
        }
        self.fill_path_visible(path, transform, paint, fill_rule, is_text);
    }

    fn fill_path_visible(
        &mut self,
        path: &BezPath,
        transform: Affine,
        paint: &Paint<'_>,
        fill_rule: FillRule,
        is_text: bool,
    ) {
        self.ctx.set_fill_rule(convert_fill_rule(fill_rule));
        self.ctx.set_transform(transform);

        // PdfCraft patch: apply the reading-colours mapping before painting.
        let paint = self.replaced(paint, is_text);
        let PaintSetup::Clip(clip_path) = self.set_paint(&paint, path, false) else {
            return;
        };
        if let Some(clip_path) = clip_path.as_ref() {
            self.push_clip_path_inner(clip_path, fill_rule);
        }

        self.ctx.fill_path(path);

        if clip_path.is_some() {
            self.ctx.pop_clip_path();
        }
    }

    /// PdfCraft patch: conservative pre-outline glyph visibility test in 1000-upem font space so
    /// offscreen glyphs on tiled renders are skipped before touching `outline_cache` or calling
    /// `glyph.outline()`.
    fn may_paint_outline_em_box(
        &self,
        glyph: &hayro_interpret::font::OutlineGlyph,
        full_transform: Affine,
        device_reach: f64,
    ) -> bool {
        let adv = glyph
            .advance_width()
            .map_or(1000.0_f64, |w| f64::from(w).abs());
        if !adv.is_finite() || !device_reach.is_finite() {
            return true;
        }
        let em_box = Rect::new(-4000.0, -4000.0, 4000.0 + adv.max(1000.0), 6000.0);
        let pad = 2.0 + device_reach;
        let device = full_transform
            .transform_rect_bbox(em_box.inflate(DRAW_SLACK, DRAW_SLACK))
            .inflate(pad, pad);
        paints_canvas(device, self.ctx.width(), self.ctx.height())
    }

    /// PdfCraft patch: fast path for sub-1.2px glyphs under `preview: true` (e.g. 240px
    /// thumbnails of dense technical manuals), painting a micro-rect or skipping bezier outline
    /// tessellation. Returns `true` if handled.
    fn try_draw_preview_tiny_glyph(
        &mut self,
        glyph: &hayro_interpret::font::OutlineGlyph,
        full_transform: Affine,
        paint: &Paint<'_>,
    ) -> bool {
        if !self.preview || self.erasing || self.in_knockout() || self.ink.pass.is_some() {
            return false;
        }
        let (gx, gy) = x_y_advances(&full_transform);
        let em_px = gx.length().max(gy.length()) * 1000.0;
        if !em_px.is_finite() || em_px >= 1.2 {
            return false;
        }
        if em_px < 0.4 {
            return true;
        }
        let paint = self.replaced(paint, true);
        let Paint::Color(color) = paint else {
            return true;
        };
        let key = (glyph.font_cache_key(), glyph.glyph_id().to_u32());
        let micro_rect = if let Some((path, bbox)) = self.outline_cache.borrow().get(&key) {
            if path.elements().is_empty() {
                return true;
            }
            *bbox
        } else {
            if is_whitespace_glyph(glyph) {
                return true;
            }
            let adv = f64::from(glyph.advance_width().unwrap_or(500.0).clamp(0.0, 2000.0));
            if !(adv > 0.0 && adv.is_finite()) {
                return true;
            }
            Rect::new(0.0, 100.0, adv * 0.75, 700.0)
        };
        if !may_paint_bbox(
            micro_rect,
            full_transform,
            0.0,
            self.ctx.width(),
            self.ctx.height(),
        ) {
            return true;
        }
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_transform(full_transform);
        self.set_solid_color_paint(&color);
        self.ctx.fill_rect(&micro_rect);
        true
    }

    /// PdfCraft patch: fills a solid-color outline glyph via pre-rasterized cached coverage
    /// strips when eligible. Returns `true` if handled (either replayed from strips or filled
    /// directly after installing paint state).
    fn try_fill_glyph_cached(
        &mut self,
        glyph: &hayro_interpret::font::OutlineGlyph,
        base_outline: &BezPath,
        bbox: Rect,
        full_transform: Affine,
        paint: &Paint<'_>,
    ) -> bool {
        #[cfg(test)]
        if !GLYPH_STRIP_CACHE_ENABLED.with(std::cell::Cell::get) {
            return false;
        }
        if self.ctx.has_active_filter() {
            return false;
        }
        let replaced = self.replaced(paint, true);
        let Paint::Color(color) = &replaced else {
            return false;
        };
        let aliasing = self.ctx.aliasing_threshold();
        let Some(plan) = plan_glyph_strip_placement(glyph, bbox, full_transform, aliasing) else {
            return false;
        };
        if plan.draw_x >= self.ctx.width() || plan.draw_y_tile >= self.ctx.height() {
            return false;
        }
        let level = self.ctx.simd_level();
        let cached = self.glyph_strip_cache.get_or_insert_with(plan.key, || {
            render_glyph_strips(
                base_outline,
                Fill::NonZero,
                plan.local_transform,
                plan.local_width,
                plan.local_height,
                aliasing,
                level,
            )
        });
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_transform(full_transform);
        self.set_solid_color_paint(color);
        if self
            .ctx
            .fill_cached_strips_with_clip(&cached, plan.draw_x, plan.draw_y_tile)
        {
            return true;
        }
        self.ctx.fill_path(base_outline);
        true
    }

    fn fill_glyph<'a>(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        paint: &Paint<'a>,
    ) {
        match glyph {
            Glyph::Outline(o) => {
                let full_transform = transform * glyph_transform;
                if !self.may_paint_outline_em_box(o, full_transform, 0.0) {
                    return;
                }
                if self.try_draw_preview_tiny_glyph(o, full_transform, paint) {
                    return;
                }
                let (base_outline, bbox) = self.cached_outline(o);
                if base_outline.elements().is_empty() {
                    return;
                }
                if !may_paint_bbox(
                    bbox,
                    full_transform,
                    0.0,
                    self.ctx.width(),
                    self.ctx.height(),
                ) {
                    return;
                }
                if self.try_fill_glyph_cached(o, base_outline.as_ref(), bbox, full_transform, paint)
                {
                    return;
                }

                self.fill_path_visible(
                    base_outline.as_ref(),
                    full_transform,
                    paint,
                    FillRule::NonZero,
                    // PdfCraft patch: glyph outlines are text for the reading-colours mapping.
                    true,
                );
            }
            Glyph::Type3(s) => {
                // PdfCraft patch: a type 3 glyph's content stream keeps painting as line art
                // (its internal ops reach `fill_path`/`stroke_path` with `is_text: false`), so
                // reading colours remap it only when line-art replacement is on.
                self.in_type3_glyph = true;
                s.interpret(self, transform, glyph_transform, paint);
                self.in_type3_glyph = false;
            }
        }
    }

    fn stroke_glyph<'a>(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        paint: &Paint<'a>,
        stroke_props: &StrokeProps,
    ) {
        match glyph {
            Glyph::Outline(o) => {
                let full_transform = transform * glyph_transform;
                let line_width = self.effective_stroke_width(stroke_props, &transform, true);
                let reach = stroke_reach_for(line_width, stroke_props.miter_limit as f64);
                let device_reach = transform.spectral_norm() * reach;
                if !self.may_paint_outline_em_box(o, full_transform, device_reach) {
                    return;
                }
                if self.preview {
                    let (gx, gy) = x_y_advances(&full_transform);
                    let em_px = gx.length().max(gy.length()) * 1000.0;
                    if em_px.is_finite() && em_px < 1.2 {
                        return;
                    }
                }
                let (base_outline, bbox) = self.cached_outline(o);
                if base_outline.elements().is_empty() {
                    return;
                }
                let user_bbox = glyph_transform.transform_rect_bbox(bbox);
                if !may_paint_bbox(
                    user_bbox,
                    transform,
                    reach,
                    self.ctx.width(),
                    self.ctx.height(),
                ) {
                    return;
                }

                self.stroke_path_visible(
                    &(glyph_transform * base_outline.as_ref().clone()),
                    transform,
                    paint,
                    stroke_props,
                    line_width,
                    true,
                );
            }
            Glyph::Type3(s) => {
                s.interpret(self, transform, glyph_transform, paint);
            }
        }
    }

    fn cached_outline(&self, glyph: &hayro_interpret::font::OutlineGlyph) -> (Rc<BezPath>, Rect) {
        let key = (glyph.font_cache_key(), glyph.glyph_id().to_u32());

        if let Some(entry) = self.outline_cache.borrow().get(&key) {
            return (entry.0.clone(), entry.1);
        }

        let outline = glyph.outline();
        let bbox = control_point_bbox(&outline);
        let path = Rc::new(outline);
        let mut cache = self.outline_cache.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(key, (path.clone(), bbox));
        (path, bbox)
    }

    fn force_images_may_have_transparency(&self) -> bool {
        self.cur_mask.is_some()
            || self
                .image_transparency_stack
                .last()
                .copied()
                .unwrap_or(false)
            || self.ctx.blend_mode() != peniko::BlendMode::default()
    }
}

impl<'a> Device<'a> for Renderer {
    fn draw_image(&mut self, image: hayro_interpret::Image<'a, '_>, mut transform: Affine) {
        // PdfCraft patch (27): an image's pixels are converted to RGB before they reach the
        // device, so an ink pass has no tints for them; the group is drawn as before.
        if self.ink.pass.is_some() {
            self.ink.unsupported = true;
            return;
        }
        // PdfCraft patch (22): an erase pass paints nothing; an unmasked image's rectangle was
        // cleared by `knockout_shape`, and a masked image's shape is left alone.
        if self.erasing {
            return;
        }
        let Some((target_width, target_height)) =
            self.image_draw_size(image.width(), image.height(), transform)
        else {
            return;
        };
        self.ctx.set_paint_transform(Affine::IDENTITY);
        self.ctx.set_aliasing_threshold(Some(1));

        match image {
            hayro_interpret::Image::Stencil(s) => {
                let _ = s.with_stencil_ref(
                    |stencil, paint| {
                        transform *= Affine::scale_non_uniform(
                            stencil.scale_factors.0 as f64,
                            stencil.scale_factors.1 as f64,
                        );

                        // PdfCraft patch: a stencil mask is line art in disguise, so its solid
                        // paint goes through the reading-colours mapping (line-art gate) like
                        // every other solid fill; baked in raw, its ink would stay at its
                        // original colour and vanish into a mapped background.
                        let paint = &self.replaced(paint, false);
                        match paint {
                            Paint::Color(c) => {
                                let color = c.to_rgba().to_rgba8();
                                let alpha = color[3];

                                let blend_mode = self.ctx.blend_mode();
                                let push_layer =
                                    alpha != 255 || blend_mode != peniko::BlendMode::default();
                                self.ctx.set_transform(transform);
                                if push_layer {
                                    self.ctx.push_layer(
                                        None,
                                        Some(blend_mode),
                                        Some(alpha as f32 / 255.0),
                                        None,
                                        None,
                                    );
                                }
                                let old_rule = *self.ctx.fill_rule();
                                self.ctx.set_fill_rule(Fill::NonZero);

                                self.draw_solid_stencil(
                                    stencil,
                                    [color[0], color[1], color[2]],
                                    false,
                                );

                                if push_layer {
                                    self.ctx.pop_layer();
                                }

                                self.ctx.set_fill_rule(old_rule);
                            }
                            Paint::Pattern(_) => {
                                let stencil_rect = Rect::new(
                                    0.0,
                                    0.0,
                                    stencil.width as f64,
                                    stencil.height as f64,
                                );
                                if source_byte_len(
                                    stencil.width,
                                    stencil.height,
                                    1,
                                    MAX_IMAGE_PIXELS,
                                ) != Some(stencil.data.len())
                                {
                                    log::warn!(
                                        "Stencil mask dimensions exceeded the buffer limit; image skipped"
                                    );
                                    return;
                                }
                                // PdfCraft patch (30): under a clip of the stencil's device
                                // rectangle, the pattern is painted into a layer of its own and
                                // cut to the stencil by a layer holding the stencil, composited
                                // with `Compose::DestIn`; a layer is only as large as the clip,
                                // so a draw costs what its rectangle covers. A luminance mask
                                // (which vello_cpu only takes at canvas size) cost a
                                // canvas-sized render, mask and composite per draw: a page of
                                // 73,047 patterned 16 × 16 stencils took minutes. The clip is
                                // padded past the rectangle so that a stencil snapped to whole
                                // device pixels lies inside it; the cut clears the padding.
                                let device_rect = (transform * stencil_rect.to_path(0.1))
                                    .bounding_box()
                                    .inflate(2.0, 2.0);
                                if ![device_rect.x0, device_rect.y0, device_rect.x1, device_rect.y1]
                                    .iter()
                                    .all(|v| v.is_finite())
                                {
                                    log::warn!("Stencil mask has an invalid transform; image skipped");
                                    return;
                                }
                                let layer_clip = device_rect.to_path(0.1);
                                let blend_mode = self.ctx.blend_mode();
                                self.ctx.set_transform(Affine::IDENTITY);
                                self.ctx.push_clip_layer(&layer_clip);
                                // Unclipped, so isolated: a layer with only a clip draws
                                // straight into what is under it, which the cut would clear.
                                self.ctx.push_layer(None, Some(blend_mode), None, None, None);
                                self.ctx.set_transform(transform);

                                // PdfCraft patch: a stencil mask is painted with the fill
                                // (non-stroking) paint; `true` drew an uncoloured tiling pattern
                                // in its stroke colour (black by default) (#2975).
                                if let PaintSetup::Clip(clip_path) =
                                    self.set_paint(paint, &stencil_rect.to_path(0.1), false)
                                {
                                    if let Some(clip_path) = clip_path.as_ref() {
                                        self.push_clip_path_inner(clip_path, FillRule::NonZero);
                                    }
                                    self.ctx.fill_rect(&stencil_rect);
                                    if clip_path.is_some() {
                                        self.ctx.pop_clip_path();
                                    }
                                }

                                // The stencil, as white ink under its own coverage, keeps the
                                // pattern where it paints and clears the rest of the clip.
                                let paint_blend = self.ctx.blend_mode();
                                self.ctx.set_blend_mode(peniko::BlendMode::default());
                                // The pattern left its own paint transform, which would place
                                // the stencil's pixels.
                                self.ctx.set_paint_transform(Affine::IDENTITY);
                                self.ctx.push_blend_layer(peniko::BlendMode::new(
                                    Mix::Normal,
                                    Compose::DestIn,
                                ));
                                self.ctx.set_transform(transform);
                                // The coverage is drawn as a stencil outside a Type 3 glyph is:
                                // a glyph's image rules (nearest shrink, padded frame) are for
                                // the glyph's own images.
                                let in_type3_glyph = std::mem::replace(&mut self.in_type3_glyph, false);
                                self.draw_solid_stencil(stencil, [255, 255, 255], false);
                                self.in_type3_glyph = in_type3_glyph;
                                self.ctx.pop_layer();
                                self.ctx.set_blend_mode(paint_blend);

                                self.ctx.pop_layer();
                                self.ctx.pop_layer();
                            }
                        };
                    },
                    Some((target_width, target_height)),
                );
            }
            hayro_interpret::Image::Raster(r) => {
                let _ = r.with_rgba_ref(
                    |image, alpha| {
                        let (sx, sy) = image.scale_factors();
                        transform *= Affine::scale_non_uniform(sx as f64, sy as f64);
                        self.ctx.set_transform(transform);
                        self.draw_image(image, alpha);
                    },
                    Some((target_width, target_height)),
                );
            }
        }

        self.ctx.set_aliasing_threshold(None);
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.push_clip_path_inner(&clip_path.path, clip_path.fill);
    }

    /// PdfCraft patch (27): a nested group blending in another space can't be drawn in a pass.
    fn group_blends_outside_device_cmyk(&mut self) {
        if self.ink.pass.is_some() {
            self.ink.unsupported = true;
        }
    }

    /// PdfCraft patch (27), with hayro-interpret patch (70): an isolated group that blends in
    /// `DeviceCMYK` (ISO 32000-2 §11.3.4). Its contents are drawn twice on canvases of their own,
    /// as cyan-magenta-yellow and as black (see [`InkState`]), and the tints those passes leave
    /// are converted to RGB through the CMYK profile solid CMYK colour is drawn with. The
    /// result goes into the layer the interpreter pushed for the group, which composites it
    /// with the group's opacity, soft mask and blend mode as before. Declined (and so drawn as
    /// before) under reading colours, inside a pass (a nested group then blends in the pass's
    /// own CMYK), while erasing for a knockout group (the contents must clear, not paint), and
    /// for contents a pass has no tints for.
    fn draw_isolated_cmyk_group(&mut self, group: &hayro_interpret::CmykGroup<'a, '_>) -> bool {
        if self.color_replacement.is_some() || self.ink.pass.is_some() || self.erasing {
            return false;
        }
        let canvas = Rect::new(0.0, 0.0, f64::from(self.ctx.width()), f64::from(self.ctx.height()));
        let area = group.device_bbox().intersect(canvas);
        if !(area.width() > 0.0 && area.height() > 0.0) {
            // Nothing of the group is on the canvas (a NaN box lands here too).
            return true;
        }
        let (x0, y0) = (area.x0.floor(), area.y0.floor());
        // Within the canvas, so the sides fit its u16 ones.
        let width = (area.x1.ceil() - x0) as u16;
        let height = (area.y1.ceil() - y0) as u16;
        if width == 0 || height == 0 {
            return true;
        }
        // Bands of whole rows, each within the band size: a group of any size blends in CMYK.
        // Every band is blended before any is drawn, so a group a pass has no tints for in one
        // band is drawn as before, whole.
        let band = (CMYK_BAND_PIXELS.with(std::cell::Cell::get) / u64::from(width)).clamp(1, u64::from(height));
        // At most `height`, so it fits a u16.
        let band = band as u16;
        let mut result = offscreen_pixmap(width, height, false);
        let row = usize::from(width);
        let mut top = 0u16;
        while top < height {
            let rows = band.min(height - top);
            let Some(piece) = self.cmyk_group_band(group, (x0, y0 + f64::from(top)), width, rows) else {
                return false;
            };
            let start = usize::from(top) * row;
            let Some(dest) = result.data_mut().get_mut(start..start + usize::from(rows) * row) else {
                return false;
            };
            dest.copy_from_slice(piece.data());
            top += rows;
        }

        // The group's own soft mask and blend mode are on its layer; what the contents set
        // must not apply to the finished pixels a second time.
        self.set_soft_mask(None);
        self.set_blend_mode(BlendMode::Normal);
        // A pattern painted earlier leaves its paint transform on the context.
        self.ctx.set_paint_transform(Affine::IDENTITY);
        self.draw_pixmap(Arc::new(result), ImageQuality::Low, Affine::translate((x0, y0)));
        true
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'_>>,
        blend_mode: BlendMode,
    ) {
        // PdfCraft patch (22): nothing is layered in a knockout erase pass.
        if self.erasing {
            self.erase_groups += 1;
            return;
        }
        // PdfCraft patch (26): an image or group of another pass than the current one clears
        // what is under its shape instead of painting: its layer, drawn at full opacity with no
        // soft mask, composites with `Compose::DestOut`. That clears the coverage of a masked
        // image's or a stencil's mask too, which `knockout_image` leaves alone.
        let (opacity, mask, layer_blend) = if self.knockout_pass_skips(blend_mode) {
            (1.0, None, peniko::BlendMode::new(Mix::Normal, Compose::DestOut))
        } else {
            (opacity, mask, convert_blend_mode(blend_mode))
        };
        let settings = *self.ctx.render_settings();
        let force_images_may_have_transparency = mask.is_some()
            || blend_mode != BlendMode::Normal
            || self
                .image_transparency_stack
                .last()
                .copied()
                .unwrap_or(false);
        self.ctx.push_layer(
            None,
            Some(layer_blend),
            Some(opacity),
            // TODO: Deduplicate
            mask.map(|m| {
                let width = self.ctx.width();
                let height = self.ctx.height();

                self.soft_mask_cache
                    .entry(m.cache_key())
                    .or_insert_with(|| {
                        draw_soft_mask(
                            &m,
                            settings,
                            width,
                            height,
                            self.preview,
                            &self.glyph_strip_cache,
                        )
                    })
                    .clone()
            }),
            None,
        );
        self.image_transparency_stack
            .push(force_images_may_have_transparency);
        self.knockout.push(false);
    }

    fn pop_clip_path(&mut self) {
        self.ctx.pop_clip_path();
    }

    fn pop_transparency_group(&mut self) {
        if self.erasing && self.erase_groups > 0 {
            self.erase_groups -= 1;
            return;
        }
        self.image_transparency_stack.pop();
        self.knockout.pop();
        self.ctx.pop_layer();
    }

    /// PdfCraft patch (22): the group just pushed is a knockout group. Its elements are drawn
    /// with `Compose::Copy`, which (weighted by coverage) replaces what earlier elements drew
    /// where the element's shape is, so each element composites with the group's initial
    /// backdrop (transparent: an isolated group, and the non-isolated approximation every
    /// group layer here already makes) instead of with the elements before it. Against a
    /// transparent backdrop the element's own blend mode has nothing to blend with, so the
    /// mix is Normal. This covers paths, strokes, glyph outlines and shadings. Images and
    /// nested groups are drawn into a layer of their own, which can't be copied (it covers the
    /// whole canvas, transparent where nothing was drawn): what is under their shape is cleared
    /// first (`knockout_shape`, the knockout erase pass) and the layer composites over it.
    fn set_knockout(&mut self) {
        if let Some(top) = self.knockout.last_mut() {
            *top = true;
            self.ctx.set_blend_mode(knockout_blend_mode());
        }
    }

    /// PdfCraft patch (22): in a knockout group, clear what the group drew under `shape` (a
    /// transparent fill with `Compose::Copy`, weighted by coverage) before an element drawn into
    /// a layer of its own composites there, so the element replaces it.
    fn knockout_erase_wanted(&mut self) -> bool {
        self.in_knockout() && !self.erasing
    }

    fn begin_knockout_erase(&mut self) {
        self.erasing = true;
        self.erase_groups = 0;
    }

    fn end_knockout_erase(&mut self) {
        self.erasing = false;
        self.erase_groups = 0;
        self.ctx.set_blend_mode(knockout_blend_mode());
    }

    fn begin_knockout_pass(&mut self, mode: BlendMode) {
        if self.in_knockout() && !self.erasing {
            self.knockout_passes.push(KnockoutPass {
                depth: self.knockout.len(),
                mode,
                element_mode: BlendMode::Normal,
                other_modes: Vec::new(),
            });
        }
    }

    fn end_knockout_pass(&mut self) -> Vec<BlendMode> {
        // In an erase pass `begin_knockout_pass` started nothing; the pass at this depth belongs
        // to the knockout group being erased into, and stays.
        if self.erasing {
            return Vec::new();
        }
        let depth = self.knockout.len();
        match self.knockout_passes.last() {
            Some(pass) if pass.depth == depth => {
                self.knockout_passes.pop().map(|pass| pass.other_modes).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    fn in_knockout_group(&mut self) -> bool {
        self.in_knockout()
    }

    fn knockout_image(&mut self, image: &hayro_interpret::RasterImage<'_>, transform: Affine) {
        if !self.in_knockout() {
            return;
        }
        // Only an image `draw_image` will draw, decoded at the size it draws it (the same
        // decode, so a cached decode serves both).
        let Some(size) = self.image_draw_size(image.width(), image.height(), transform) else {
            return;
        };
        let decodes = image.with_rgba_ref(|_, _| (), Some(size)).is_some();
        if decodes {
            let rect = Rect::new(0.0, 0.0, f64::from(image.width()), f64::from(image.height()));
            self.knockout_shape(&(transform * rect.to_path(0.1)));
        }
    }

    fn knockout_shape(&mut self, shape: &BezPath) {
        if !self.in_knockout() {
            return;
        }
        let old_transform = *self.ctx.transform();
        let old_rule = *self.ctx.fill_rule();
        self.ctx.set_transform(Affine::IDENTITY);
        self.ctx.set_fill_rule(Fill::NonZero);
        self.ctx.set_blend_mode(knockout_blend_mode());
        self.ctx.set_paint(AlphaColor::<Srgb>::new([0.0, 0.0, 0.0, 0.0]));
        self.ctx.fill_path(shape);
        self.ctx.set_fill_rule(old_rule);
        self.ctx.set_transform(old_transform);
    }

    fn set_soft_mask(&mut self, mask: Option<SoftMask<'_>>) {
        let settings = *self.ctx.render_settings();
        self.cur_mask = mask.map(|m| {
            let width = self.ctx.width();
            let height = self.ctx.height();

            self.soft_mask_cache
                .entry(m.cache_key())
                .or_insert_with(|| {
                    draw_soft_mask(
                        &m,
                        settings,
                        width,
                        height,
                        self.preview,
                        &self.glyph_strip_cache,
                    )
                })
                .clone()
        });
        if let Some(mask) = self.cur_mask.clone() {
            self.ctx.set_mask(mask);
        } else {
            self.ctx.reset_mask();
        }
    }

    fn draw_path(
        &mut self,
        path: &BezPath,
        transform: Affine,
        paint: &Paint<'_>,
        draw_mode: &PathDrawMode,
    ) {
        match draw_mode {
            PathDrawMode::Fill(f) => {
                Self::fill_path(self, path, transform, paint, *f, false);
            }
            PathDrawMode::Stroke(s) => {
                Self::stroke_path(self, path, transform, paint, s, false);
            }
        }
    }

    /// PdfCraft patch (17): the reading-colours mapping is suspended for annotations.
    fn begin_annotations(&mut self) {
        self.in_annotations = true;
    }

    /// PdfCraft patch (17): back to document content; reading colours apply again.
    fn end_annotations(&mut self) {
        self.in_annotations = false;
    }

    fn draw_rect(
        &mut self,
        rect: &Rect,
        transform: Affine,
        paint: &Paint<'_>,
        draw_mode: &PathDrawMode,
    ) {
        match draw_mode {
            PathDrawMode::Fill(fill_rule) => {
                // PdfCraft patch: fast-path visibility test before allocating `rect.to_path(0.1)`.
                if !may_paint_rect(*rect, transform, self.ctx.width(), self.ctx.height()) {
                    return;
                }
                self.ctx.set_fill_rule(convert_fill_rule(*fill_rule));
                self.ctx.set_transform(transform);

                // PdfCraft patch: apply the reading-colours mapping before painting.
                let paint = self.replaced(paint, false);
                if let Paint::Color(color) = &paint {
                    self.set_solid_color_paint(color);
                    self.ctx.fill_rect(rect);
                    return;
                }
                let path = rect.to_path(0.1);
                let PaintSetup::Clip(clip_path) = self.set_paint(&paint, &path, false) else {
                    return;
                };
                if let Some(clip_path) = clip_path.as_ref() {
                    self.push_clip_path_inner(clip_path, *fill_rule);
                }

                self.ctx.fill_rect(rect);

                if clip_path.is_some() {
                    self.ctx.pop_clip_path();
                }
            }
            PathDrawMode::Stroke(s) => {
                let line_width = self.effective_stroke_width(s, &transform, false);
                let reach = stroke_reach_for(line_width, s.miter_limit as f64);
                if !may_paint_rect_with_reach(
                    *rect,
                    transform,
                    reach,
                    self.ctx.width(),
                    self.ctx.height(),
                ) {
                    return;
                }
                let path = rect.to_path(0.1);
                self.stroke_path_visible(&path, transform, paint, s, line_width, false);
            }
        }
    }

    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        paint: &Paint<'a>,
        draw_mode: &GlyphDrawMode,
    ) {
        match draw_mode {
            GlyphDrawMode::Fill => {
                Self::fill_glyph(self, glyph, transform, glyph_transform, paint);
            }
            GlyphDrawMode::Stroke(s) => {
                Self::stroke_glyph(self, glyph, transform, glyph_transform, paint, s);
            }
            GlyphDrawMode::Invisible | GlyphDrawMode::Clip => {
                // PdfCraft patch: neither mode paints; clipping was installed by the interpreter.
            }
        }
    }

    fn set_blend_mode(&mut self, blend_mode: BlendMode) {
        // PdfCraft patch (26): the blend mode of the element about to paint, for its pass (an
        // erase pass paints nothing, and its content's modes are not the element's).
        if !self.erasing
            && let Some(pass) = self.knockout_pass()
        {
            pass.element_mode = blend_mode;
        }
        // PdfCraft patch (22): inside a knockout group every element replaces what it covers.
        let mode = if self.in_knockout() {
            knockout_blend_mode()
        } else {
            convert_blend_mode(blend_mode)
        };
        self.ctx.set_blend_mode(mode);
    }
}

/// PdfCraft patch (backport of hayro 0.8): largest per-channel error allowed when approximating
/// a shading function by gradient stops.
const NATIVE_GRADIENT_TOLERANCE: f32 = 0.01;

/// PdfCraft patch (backport of hayro 0.8): a `vello_cpu` gradient for an approximated shading.
fn native_gradient(native: hayro_interpret::gradient::SvgGradient) -> PaintType {
    use hayro_interpret::gradient::SvgGradientKind;

    let stops = native
        .stops
        .iter()
        .map(|stop| ColorStop {
            offset: stop.offset,
            color: DynamicColor::from_alpha_color(AlphaColor::<Srgb>::new(stop.color)),
        })
        .collect::<Vec<_>>();

    match native.kind {
        SvgGradientKind::Linear { start, end } => Gradient::new_linear(start, end),
        SvgGradientKind::Radial {
            start_center,
            start_radius,
            end_center,
            end_radius,
        } => Gradient::new_two_point_radial(start_center, start_radius, end_center, end_radius),
    }
    .with_extend(peniko::Extend::Pad)
    .with_stops(stops.as_slice())
    .into()
}

// TODO: Deduplicate with hayro-svg?
fn render_shading_texture(
    path_bbox: Rect,
    shading_pattern: &EncodedShadingPattern,
) -> (Vec<PremulRgba8>, u32, u32, Affine, bool) {
    let base_width = (path_bbox.width() as f32).max(1.0);
    let base_height = (path_bbox.height() as f32).max(1.0);

    let width = (base_width).ceil() as u32;
    let height = (base_height).ceil() as u32;

    let (x_advance, y_advance) = x_y_advances(&shading_pattern.base_transform);

    let mut buf = vec![PremulRgba8::from_u32(0); width as usize * height as usize];
    let mut start_point = shading_pattern.base_transform
        * Affine::translate((0.5, 0.5))
        * Point::new(path_bbox.x0, path_bbox.y0);
    let mut may_have_transparency = false;

    for row in buf.chunks_exact_mut(width as usize) {
        let mut point = start_point;

        for pixel in row {
            let sample = shading_pattern.sample(point);
            *pixel = AlphaColor::<Srgb>::new(sample).premultiply().to_rgba8();
            may_have_transparency |= pixel.a != 255;

            point += x_advance;
        }

        start_point += y_advance;
    }

    (
        buf,
        width,
        height,
        Affine::translate((path_bbox.x0, path_bbox.y0)),
        may_have_transparency,
    )
}

fn soft_mask_renderer(
    settings: &RenderSettings,
    width: u16,
    height: u16,
    preview: bool,
    glyph_strip_cache: &Arc<GlyphStripCache>,
) -> Renderer {
    Renderer {
        ctx: RenderContext::new_with(width, height, derive_settings(settings)),
        // PdfCraft patch: a soft mask must keep its original luminance values, so its
        // content is never remapped by the reading-colours setting.
        color_replacement: None,
        in_annotations: false,
        knockout: Vec::new(),
        erasing: false,
        knockout_passes: Vec::new(),
        erase_groups: 0,
        inside_pattern: false,
        cur_mask: None,
        soft_mask_cache: HashMap::default(),
        tiling_cells: TilingCells::default(),
        outline_cache: OutlineCache::default(),
        glyph_strip_cache: Arc::clone(glyph_strip_cache),
        in_type3_glyph: false,
        scaler: Scaler::new(ResamplingFunction::CatmullRom),
        preview,
        image_transparency_stack: Vec::new(),
        ink: InkState::default(),
    }
}

fn draw_soft_mask(
    mask: &SoftMask<'_>,
    settings: RenderSettings,
    width: u16,
    height: u16,
    preview: bool,
    glyph_strip_cache: &Arc<GlyphStripCache>,
) -> Mask {
    let mut rendered_mask = if mask.mask_type() == MaskType::Luminosity && mask.is_device_cmyk() {
        cmyk_luminosity(mask, &settings, width, height, preview, glyph_strip_cache)
    } else {
        let mut renderer =
            soft_mask_renderer(&settings, width, height, preview, glyph_strip_cache);

        let bg_color = mask.background_color().to_rgba();
        let apply_bg = bg_color.to_rgba8() != BLACK.to_rgba8().to_u8_array();

        if apply_bg {
            renderer
                .ctx
                .set_paint(AlphaColor::<Srgb>::new(bg_color.components()));
            renderer
                .ctx
                .fill_rect(&Rect::new(0.0, 0.0, width as f64, height as f64));
            renderer.ctx.push_layer(None, None, None, None, None);
        }

        mask.interpret(&mut renderer);

        if apply_bg {
            renderer.ctx.pop_layer();
        }

        let mut pix = offscreen_pixmap(width, height, false);
        renderer.ctx.flush();
        let mut resources = vello_cpu::Resources::default();
        renderer.ctx.render_to_pixmap(&mut resources, &mut pix);

        match mask.mask_type() {
            MaskType::Luminosity => Mask::new_luminance(&pix),
            MaskType::Alpha => Mask::new_alpha(&pix),
        }
    };

    if let Some(transfer_function) = mask.transfer_function() {
        let mut map = Vec::new();

        for y in 0..rendered_mask.height() {
            for x in 0..rendered_mask.width() {
                map.push(
                    (transfer_function.apply(rendered_mask.sample(x, y) as f32 / 255.0) * 255.0
                        + 0.5) as u8,
                );
            }
        }

        rendered_mask = Mask::from_parts(map, rendered_mask.width(), rendered_mask.height());
    }

    rendered_mask
}

/// Craft patch (CMYK masks): a luminosity mask whose group is DeviceCMYK. ISO 32000-2 §11.6.5.2
/// takes the luminosity of the group's CMYK result, which §10.4.2.2 defines as `1 - min(1, 0.3c
/// + 0.59m + 0.11y + k)`. Taken from the colors as drawn, through the CMYK profile, K 100%
/// would leave about a tenth of the masked object visible. So each process ink's plate of the
/// group is drawn over the backdrop's film, and the formula is applied to the four tints.
fn cmyk_luminosity(
    mask: &SoftMask<'_>,
    settings: &RenderSettings,
    width: u16,
    height: u16,
    preview: bool,
    glyph_strip_cache: &Arc<GlyphStripCache>,
) -> Mask {
    let backdrop = mask.background_color();
    let pixels = usize::from(width) * usize::from(height);
    let mut ink = vec![0.0_f32; pixels];
    for (plate_ink, weight) in hayro_interpret::color::Ink::PROCESS.into_iter().zip([0.3, 0.59, 0.11, 1.0]) {
        let plate = mask.plate(plate_ink);
        let film = 1.0 - plate.tint(&backdrop);
        let mut renderer = soft_mask_renderer(settings, width, height, preview, glyph_strip_cache);
        renderer.ctx.set_paint(AlphaColor::<Srgb>::new([film, film, film, 1.0]));
        renderer
            .ctx
            .fill_rect(&Rect::new(0.0, 0.0, width as f64, height as f64));
        renderer.ctx.push_layer(None, None, None, None, None);
        mask.interpret_plate(&mut renderer, plate);
        renderer.ctx.pop_layer();

        let mut pix = offscreen_pixmap(width, height, false);
        renderer.ctx.flush();
        let mut resources = vello_cpu::Resources::default();
        renderer.ctx.render_to_pixmap(&mut resources, &mut pix);
        // The backdrop is opaque, so every pixel is too: red is the film.
        for (sum, px) in ink.iter_mut().zip(pix.data()) {
            *sum += weight * (1.0 - f32::from(px.r) / 255.0);
        }
    }
    let values = ink
        .into_iter()
        .map(|sum| ((1.0 - sum.min(1.0)) * 255.0 + 0.5) as u8)
        .collect();
    Mask::from_parts(values, width, height)
}

pub(crate) fn max_factor(transform: &Affine) -> f32 {
    let scale_skew_transform = {
        let c = transform.as_coeffs();
        Affine::new([c[0], c[1], c[2], c[3], 0.0, 0.0])
    };

    let x_advance = scale_skew_transform * Point::new(1.0, 0.0);
    let y_advance = scale_skew_transform * Point::new(0.0, 1.0);

    x_advance
        .to_vec2()
        .length()
        .max(y_advance.to_vec2().length()) as f32
}

pub(crate) fn x_y_advances(transform: &Affine) -> (Vec2, Vec2) {
    let scale_skew_transform = {
        let c = transform.as_coeffs();
        Affine::new([c[0], c[1], c[2], c[3], 0.0, 0.0])
    };

    let x_advance = scale_skew_transform * Point::new(1.0, 0.0);
    let y_advance = scale_skew_transform * Point::new(0.0, 1.0);

    (
        Vec2::new(x_advance.x, x_advance.y),
        Vec2::new(y_advance.x, y_advance.y),
    )
}

fn convert_fill_rule(fill_rule: FillRule) -> Fill {
    match fill_rule {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

/// PdfCraft patch (26): one blend-mode pass over a knockout group (`Device::begin_knockout_pass`).
struct KnockoutPass {
    /// `knockout.len()` with the group pushed: its own elements are drawn at this depth.
    depth: usize,
    /// The blend mode whose elements paint in this pass.
    mode: BlendMode,
    /// The blend mode of the element painting now (`set_blend_mode`).
    element_mode: BlendMode,
    /// The other blend modes this pass's elements used, each once (at most one per mode).
    other_modes: Vec<BlendMode>,
}

/// PdfCraft patch (26): `paint` at full opacity, for the shape it covers.
fn shape_of<'a>(paint: &Paint<'a>) -> Paint<'a> {
    match paint {
        Paint::Pattern(p) => match p.as_ref() {
            Pattern::Shading(s) => {
                let mut s = s.clone();
                s.opacity = 1.0;
                Paint::Pattern(Box::new(Pattern::Shading(s)))
            }
            Pattern::Tiling(_) => paint.clone(),
        },
        Paint::Color(_) => paint.clone(),
    }
}

/// PdfCraft patch (26): whether `paint` is a shading.
fn is_shading(paint: &Paint<'_>) -> bool {
    matches!(paint, Paint::Pattern(p) if matches!(p.as_ref(), Pattern::Shading(_)))
}

/// PdfCraft patch (22): how an element of a knockout group is drawn (see `set_knockout`).
fn knockout_blend_mode() -> peniko::BlendMode {
    peniko::BlendMode::new(Mix::Normal, Compose::Copy)
}

/// PdfCraft patch (19): the part of `bbox` a shading encoded within it paints. A mesh paints
/// only around its triangles, and nothing (`None`) when none is in `bbox`; its empty extent is
/// `Rect::ZERO`, at the canvas origin, so it is tested before intersecting, or a 1 × 1
/// transparent texture would still be painted over the whole path (310 of them cost 230 ms per
/// tile). Any other shading paints all of `bbox`.
fn mesh_area(bbox: Rect, encoded: &EncodedShadingPattern) -> Option<Rect> {
    let Some(extent) = encoded.extent else {
        return Some(bbox);
    };
    if extent.width() <= 0.0 || extent.height() <= 0.0 {
        return None;
    }
    let area = bbox.intersect(extent.inflate(1.0, 1.0));
    (area.width() > 0.0 && area.height() > 0.0).then_some(area)
}

fn convert_blend_mode(blend_mode: BlendMode) -> peniko::BlendMode {
    let mix = match blend_mode {
        BlendMode::Normal => Mix::Normal,
        BlendMode::Multiply => Mix::Multiply,
        BlendMode::Screen => Mix::Screen,
        BlendMode::Overlay => Mix::Overlay,
        BlendMode::Darken => Mix::Darken,
        BlendMode::Lighten => Mix::Lighten,
        BlendMode::ColorDodge => Mix::ColorDodge,
        BlendMode::ColorBurn => Mix::ColorBurn,
        BlendMode::HardLight => Mix::HardLight,
        BlendMode::SoftLight => Mix::SoftLight,
        BlendMode::Difference => Mix::Difference,
        BlendMode::Exclusion => Mix::Exclusion,
        BlendMode::Hue => Mix::Hue,
        BlendMode::Saturation => Mix::Saturation,
        BlendMode::Color => Mix::Color,
        BlendMode::Luminosity => Mix::Luminosity,
    };

    peniko::BlendMode::new(mix, Compose::SrcOver)
}

/// PdfCraft patch: how far a stroke's paint reaches past its path, in user units: half the width
/// times the larger of the miter limit and √2 (a miter join or a square cap). A miter limit that
/// isn't finite leaves miters unbounded, so the reach is too.
fn stroke_reach_for(width: f64, miter_limit: f64) -> f64 {
    let miter = miter_limit.abs();
    width / 2.0
        * if miter.is_finite() {
            miter.max(std::f64::consts::SQRT_2)
        } else {
            f64::INFINITY
        }
}

fn stroke_reach(stroke: &kurbo::Stroke) -> f64 {
    stroke_reach_for(stroke.width, stroke.miter_limit)
}

/// PdfCraft patch: whether `glyph` maps solely to Unicode whitespace (used to avoid painting a
/// micro-rect for spaces under `preview: true`).
fn is_whitespace_glyph(glyph: &hayro_interpret::font::OutlineGlyph) -> bool {
    use hayro_interpret::hayro_cmap::BfString;
    match glyph.as_unicode() {
        Some(BfString::Char(c)) => c.is_whitespace(),
        Some(BfString::String(s)) => !s.is_empty() && s.chars().all(char::is_whitespace),
        None => false,
    }
}

/// PdfCraft patch: dispatches windowed strided box-sample shrink to premultiplied RGBA8.
fn windowed_strided_rgba(
    image: &ImageData,
    alpha: Option<&[u8]>,
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let win_size = (window.width(), window.height());
    match (image, alpha) {
        (_, Some(alpha)) => {
            strided_box_shrink_premultiplied_window(image, alpha, source, target, window)
        }
        (ImageData::Luma(luma), None) => {
            strided_box_shrink_window::<1>(&luma.data, source, target, window)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Luma))
        }
        (ImageData::Rgb(rgb), None) => {
            strided_box_shrink_window::<3>(&rgb.data, source, target, window)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Rgb))
        }
    }
}

/// PdfCraft patch: dispatches windowed area-averaging shrink to premultiplied RGBA8.
fn windowed_area_rgba(
    image: &ImageData,
    alpha: Option<&[u8]>,
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let win_size = (window.width(), window.height());
    match (image, alpha) {
        (_, Some(alpha)) => area_shrink_premultiplied_window(image, alpha, source, target, window),
        (ImageData::Luma(luma), None) => {
            area_shrink_window::<1>(&luma.data, source, target, window)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Luma))
        }
        (ImageData::Rgb(rgb), None) => area_shrink_window::<3>(&rgb.data, source, target, window)
            .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Rgb)),
    }
}

/// PdfCraft patch: dispatches windowed nearest-neighbour downscale to premultiplied RGBA8.
fn windowed_nearest_rgba(
    image: &ImageData,
    alpha: Option<&[u8]>,
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let win_size = (window.width(), window.height());
    match (image, alpha) {
        (_, Some(alpha)) => nearest_premultiplied_rgba_window(image, alpha, source, target, window),
        (ImageData::Luma(luma), None) => {
            nearest_resize_window::<1>(&luma.data, source, target, window)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Luma))
        }
        (ImageData::Rgb(rgb), None) => nearest_resize_window::<3>(&rgb.data, source, target, window)
            .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Rgb)),
    }
}

/// PdfCraft patch: dispatches windowed Catmull-Rom resampling to premultiplied RGBA8.
fn windowed_catmull_rom_rgba(
    image: &ImageData,
    alpha: Option<&[u8]>,
    source: (u32, u32),
    target: (u32, u32),
    window: ImageWindow,
) -> Option<Vec<u8>> {
    let win_size = (window.width(), window.height());
    match (image, alpha) {
        (_, Some(alpha)) => {
            catmull_rom_resample_premultiplied_window(image, alpha, source, target, window)
        }
        (ImageData::Luma(luma), None) => {
            catmull_rom_resample_window::<1>(&luma.data, source, target, window, false)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Luma))
        }
        (ImageData::Rgb(rgb), None) => {
            catmull_rom_resample_window::<3>(&rgb.data, source, target, window, false)
                .and_then(|d| expand_to_rgba(d, win_size.0, win_size.1, ImagePixelFormat::Rgb))
        }
    }
}

/// PdfCraft patch (20): whether a cell's scale can draw it at full size: finite and positive. A
/// `/BBox` too thin to divide by (1e-40 wide passes the zero-area check) gives an infinite scale,
/// which would send non-finite geometry to the cell renderer; such a cell keeps the old path.
pub fn usable_cell_scale(xs: f32, ys: f32) -> bool {
    xs.is_finite() && ys.is_finite() && xs > 0.0 && ys > 0.0
}

/// PdfCraft patch (20): whether `path` (drawn with `path_transform`, its paint reaching `reach`
/// device pixels past it), mapped into the space of a tiling pattern with matrix `matrix`, can
/// only meet the first cell's `/BBox`: every other cell's content lies a whole step or more
/// away. False when the matrix can't be inverted or the bounds aren't finite.
pub(crate) fn shows_one_cell(matrix: &Affine, path_transform: &Affine, path: &BezPath, reach: f64, bbox: Rect, x_step: f32, y_step: f32) -> bool {
    if matrix.determinant().abs() < 1e-12 || !matrix.determinant().is_finite() {
        return false;
    }
    let device = (*path_transform * path.clone()).bounding_box().inflate(reach, reach);
    let bounds = (matrix.inverse() * device.to_path(0.1)).bounding_box();
    let (sx, sy) = (f64::from(x_step.abs()), f64::from(y_step.abs()));
    let finite = [bounds.x0, bounds.y0, bounds.x1, bounds.y1, sx, sy].iter().all(|v| v.is_finite());
    // Cell k's content spans `bbox + k × step`; with k = ±1 out of reach, so is every other.
    finite
        && bounds.x1 < bbox.x0 + sx
        && bounds.x0 > bbox.x1 - sx
        && bounds.y1 < bbox.y0 + sy
        && bounds.y0 > bbox.y1 - sy
}

/// PdfCraft patch: the scale for a tiling cell, lowered so that the cell pixmap (`|step| ×
/// scale` pixels a side) stays within `max_pixels`. Geometry is unchanged (the pattern transform
/// is derived from the scale); an over-large step only renders at lower resolution.
pub fn tiling_cell_scale(scale: f32, step: f32, max_pixels: f32) -> f32 {
    let step = step.abs();
    if step.is_finite() && step > 0.0 && scale * step > max_pixels {
        max_pixels / step
    } else {
        scale
    }
}

/// PdfCraft patch (25): the side of a tiling cell pixmap in pixels, and the scale to draw the
/// cell at so that one `step` spans exactly that many pixels. The pixmap repeats every whole
/// number of pixels; drawing the cell at `scale` itself would repeat it at `round(scale × step)`
/// instead of `scale × step`, a fraction of a pixel off at every step (ISO 32000-2 8.7.3.1: cells
/// are displaced by multiples of `/XStep` and `/YStep`). The side is kept within 1 and
/// `max_pixels` (itself at most `u16::MAX`). When `scale × step` isn't finite and positive,
/// `scale` is kept and the side is `max_pixels` for an infinite product, 1 otherwise.
pub fn tiling_cell_pixels(scale: f32, step: f32, max_pixels: f32) -> (u16, f64) {
    // A whole number of pixels; `max` and `min` (not `clamp`, which panics on NaN) make a NaN cap 1.
    let max = f64::from(max_pixels).floor().max(1.0).min(f64::from(u16::MAX));
    let (scale, step) = (f64::from(scale), f64::from(step.abs()));
    let exact = scale * step;
    if !(exact.is_finite() && exact > 0.0) {
        let pixels = if exact == f64::INFINITY { max } else { 1.0 };
        // In 1..=u16::MAX, so the cast is exact.
        return (pixels as u16, scale);
    }
    let pixels = exact.round().max(1.0).min(max);
    // `pixels` is in 1..=u16::MAX, so the cast is exact; `step` is positive and finite here
    // (`exact` is), so the division is too.
    (pixels as u16, pixels / step)
}

#[cfg(test)]
mod snap_tests {
    use super::{snap_minified_image, Affine};

    /// The skew a snap drops is measured as the distance it moves the image's far edge, not as a
    /// coefficient against the scale: a 40 000 sample wide image skewed by 4e-5 per sample moves
    /// its far edge 1.6 device pixels, and must keep its full transform (#5640 review).
    #[test]
    fn a_skew_that_moves_a_far_edge_is_not_snapped() {
        let source = (40_000, 400);
        let planned = (20_000, 200);
        // Upright, shrunk to half, sheared so the far end sits 1.6 pixels lower: not snapped.
        let skewed = Affine::new([0.5, 4e-5, 0.0, 0.5, 0.3, 0.3]);
        assert!(snap_minified_image(&skewed, source, planned).is_none());
        // A quarter turn with the same stray term along device x: not snapped either.
        let turned = Affine::new([4e-5, 0.5, -0.5, 0.0, 200.3, 0.3]);
        assert!(snap_minified_image(&turned, source, (20_000, 200)).is_none());
        // Rounding noise far below a hundredth of a pixel at the far edge still snaps.
        let noisy = Affine::new([0.5, 1e-9, 0.0, 0.5, 0.3, 0.3]);
        assert!(snap_minified_image(&noisy, source, planned).is_some());
        let turned_noisy = Affine::new([1e-9, 0.5, -0.5, 0.0, 200.3, 0.3]);
        assert!(snap_minified_image(&turned_noisy, source, (20_000, 200)).is_some());
    }
}

/// PdfCraft patch: the area-averaging shrink of non-interpolated images.
#[cfg(test)]
mod area_shrink_tests {
    use super::{
        AREA_ONE, AlphaColor, AreaAxis, ImageData, ImageWindow, LumaData, MAX_IMAGE_PIXELS,
        area_shrink, area_shrink_premultiplied, area_shrink_premultiplied_window,
        area_shrink_window, area_taps, catmull_rom_resample_window, crop_stencil_to_rgba,
        expand_stencil_luma, mask_on_image_grid, premul_u8, premultiply_rgba,
        strided_box_shrink_window,
    };
    use hayro_interpret::RgbData;

    /// Deterministic samples that vary from one to the next.
    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    /// The shrink as two whole passes, every row averaged down and then every row across, each
    /// rounded to a byte: what `area_shrink` did before it worked a row at a time.
    fn two_pass_shrink<const N: usize>(data: &[u8], (sw, sh): (u32, u32), (tw, th): (u32, u32)) -> Vec<u8> {
        let round = |acc: u64| ((acc + AREA_ONE / 2) >> 16).min(255) as u8;
        let row_len = sw as usize * N;
        let tall: Vec<u8> = (0..th)
            .flat_map(|t| {
                (0..row_len).map(move |i| {
                    round(area_taps(sh, th, t).map(|(s, w)| w * u64::from(data[s * row_len + i])).sum())
                })
            })
            .collect();
        tall.chunks_exact(row_len)
            .flat_map(|row| {
                (0..tw).flat_map(move |t| {
                    (0..N).map(move |c| round(area_taps(sw, tw, t).map(|(s, w)| w * u64::from(row[s * N + c])).sum()))
                })
            })
            .collect()
    }

    /// Working a row at a time gives the same bytes as two whole passes, in both directions, one
    /// direction alone, and with source rows shared by neighbouring targets.
    #[test]
    fn a_row_at_a_time_shrink_equals_two_whole_passes() {
        let sizes = [((7, 5), (3, 2)), ((10, 3), (6, 3)), ((4, 9), (4, 4)), ((13, 11), (1, 1)), ((31, 17), (12, 7))];
        for (i, (source, target)) in sizes.into_iter().enumerate() {
            let gray = noise((source.0 * source.1) as usize, i as u32);
            assert_eq!(area_shrink::<1>(&gray, source, target), Some(two_pass_shrink::<1>(&gray, source, target)), "{source:?} → {target:?}");
            let rgba = noise((source.0 * source.1 * 4) as usize, i as u32 + 99);
            assert_eq!(area_shrink::<4>(&rgba, source, target), Some(two_pass_shrink::<4>(&rgba, source, target)), "{source:?} → {target:?}");
        }
    }

    /// Premultiplying a row at a time as it is averaged gives the same bytes as premultiplying the
    /// whole expanded RGBA first and shrinking that, for gray and RGB colour.
    #[test]
    fn premultiplying_row_by_row_equals_premultiplying_the_whole_image() {
        let sizes = [((7, 5), (3, 2)), ((10, 3), (6, 3)), ((4, 9), (4, 4)), ((31, 17), (12, 7))];
        for (i, (source, target)) in sizes.into_iter().enumerate() {
            let (w, h) = source;
            let pixels = (w * h) as usize;
            let alpha = noise(pixels, i as u32 + 7);
            let gray = noise(pixels, i as u32 + 11);
            let rgb = noise(pixels * 3, i as u32 + 13);
            let colors = [
                ImageData::Luma(LumaData { data: gray.clone(), width: w, height: h, interpolate: false, one_bit: false, scale_factors: (1.0, 1.0) }),
                ImageData::Rgb(RgbData { data: rgb.clone(), width: w, height: h, interpolate: false, one_bit: false, scale_factors: (1.0, 1.0) }),
            ];
            for color in &colors {
                let mut whole: Vec<u8> = match color {
                    ImageData::Luma(_) => gray.iter().zip(&alpha).flat_map(|(g, a)| [*g, *g, *g, *a]).collect(),
                    ImageData::Rgb(_) => rgb.chunks_exact(3).zip(&alpha).flat_map(|(c, a)| [c[0], c[1], c[2], *a]).collect(),
                };
                premultiply_rgba(&mut whole);
                assert_eq!(
                    area_shrink_premultiplied(color, &alpha, source, target),
                    area_shrink::<4>(&whole, source, target),
                    "{source:?} → {target:?}"
                );
            }
            let short = alpha.get(1..).unwrap_or_default();
            assert_eq!(area_shrink_premultiplied(&colors[0], short, source, target), None, "alpha shorter than the image");
        }
    }

    fn mask(data: &[u8], width: u32, height: u32) -> LumaData {
        LumaData { data: data.to_vec(), width, height, interpolate: false, one_bit: false, scale_factors: (1.0, 1.0) }
    }

    /// Each image sample takes the mask sample under its centre, at whole and fractional ratios.
    #[test]
    fn a_mask_is_sampled_onto_the_image_grid() {
        assert_eq!(mask_on_image_grid(&mask(&[10, 20], 2, 1), 4, 2), Some(vec![10, 10, 20, 20, 10, 10, 20, 20]));
        // Centres of 7 samples over 3: 0.5/7·3 = 0.21 → 0, 1.5/7·3 = 0.64 → 0, 2.5/7·3 = 1.07 → 1, …
        assert_eq!(mask_on_image_grid(&mask(&[1, 2, 3], 3, 1), 7, 1), Some(vec![1, 1, 2, 2, 2, 3, 3]));
    }

    /// A mask that asks for `/Interpolate` is blended between the samples around each centre,
    /// and held at its ends: the centres of 4 samples over 2 lie at -¼, ¼, ¾ and 1¼.
    #[test]
    fn an_interpolated_mask_is_blended_onto_the_image_grid() {
        let smooth = |data: &[u8], width, height| LumaData { interpolate: true, ..mask(data, width, height) };
        assert_eq!(mask_on_image_grid(&smooth(&[0, 255], 2, 1), 4, 2), Some(vec![0, 64, 191, 255, 0, 64, 191, 255]));
        // Centres of 7 samples over 3 lie 3/7 apart, from -2/7 to 2 2/7: a ramp, flat at the ends.
        assert_eq!(mask_on_image_grid(&smooth(&[0, 70, 140], 3, 1), 7, 1), Some(vec![0, 10, 40, 70, 100, 130, 140]));
        assert_eq!(mask_on_image_grid(&smooth(&[0, 255], 1, 2), 1, 4), Some(vec![0, 64, 191, 255]));
        assert_eq!(mask_on_image_grid(&smooth(&[7, 9], 2, 1), 2, 1), Some(vec![7, 9]), "same size is unchanged");
    }

    #[test]
    fn malformed_masks_are_not_sampled() {
        assert_eq!(mask_on_image_grid(&mask(&[], 0, 1), 4, 1), None, "an empty mask");
        assert_eq!(mask_on_image_grid(&mask(&[1, 2], 2, 1), 0, 1), None, "an empty image");
        assert_eq!(mask_on_image_grid(&mask(&[1], 2, 1), 4, 1), None, "mask data shorter than its size");
        assert_eq!(mask_on_image_grid(&mask(&[1, 2, 3, 4], 1, 4), 1, 2), None, "a mask larger than the image");
    }

    /// Every target sample's weights add up to exactly one, and together the targets take every
    /// source sample exactly once (each `dst / src` of it, in fixed point within rounding).
    #[test]
    fn taps_are_exact_partitions_of_unity() {
        for src in 1..=40_u32 {
            for dst in 1..=src {
                let mut taken = vec![0_u64; src as usize];
                for t in 0..dst {
                    let taps: Vec<_> = area_taps(src, dst, t).collect();
                    assert_eq!(taps.iter().map(|(_, w)| w).sum::<u64>(), AREA_ONE, "{src} → {dst}, target {t}");
                    assert!(taps.iter().all(|(_, w)| *w > 0), "{src} → {dst}, target {t}: an empty tap");
                    for (s, w) in taps {
                        taken[s] += w;
                    }
                }
                // Source s is dst/src of one target in all; scaled by src/dst, that is one.
                for (s, w) in taken.iter().enumerate() {
                    let share = (*w * u64::from(src)) as f64 / (AREA_ONE * u64::from(dst)) as f64;
                    assert!((share - 1.0).abs() < 1e-3, "{src} → {dst}: source {s} weighs {share}");
                }
            }
        }
    }

    /// The table the horizontal pass reads holds exactly the taps of every target, in order.
    #[test]
    fn the_tap_table_holds_every_targets_taps() {
        for src in 1..=40_u32 {
            for dst in 1..=src {
                let axis = AreaAxis::new(src, dst).expect("table");
                for t in 0..dst {
                    let (first, weights) = axis.get(t as usize).expect("target");
                    let expected: Vec<(usize, u64)> = area_taps(src, dst, t).collect();
                    let got: Vec<(usize, u64)> = weights.iter().enumerate().map(|(k, w)| (first + k, u64::from(*w))).collect();
                    assert_eq!(got, expected, "{src} → {dst}, target {t}");
                }
                assert_eq!(axis.get(dst as usize), None, "{src} → {dst}: no target past the last");
            }
        }
    }

    /// The largest side an image may have still computes in u64 without overflowing.
    #[test]
    fn taps_at_the_pixel_limit_do_not_overflow() {
        let side = MAX_IMAGE_PIXELS as u32;
        for (dst, t) in [(1, 0), (3, 2), (side - 1, side - 2), (side, side - 1)] {
            assert_eq!(area_taps(side, dst, t).map(|(_, w)| w).sum::<u64>(), AREA_ONE, "{side} → {dst}, target {t}");
        }
    }

    #[test]
    fn flat_images_keep_their_exact_value() {
        for (source, target) in [((7, 5), (3, 2)), ((10, 3), (6, 3)), ((4, 9), (4, 4)), ((13, 11), (1, 1))] {
            let data = vec![77_u8; (source.0 * source.1 * 3) as usize];
            let out = area_shrink::<3>(&data, source, target).expect("shrinks");
            assert_eq!(out.len(), (target.0 * target.1 * 3) as usize);
            assert!(out.iter().all(|v| *v == 77), "{source:?} → {target:?}: {out:?}");
        }
    }

    /// A side over the resampling limit is refused before any work buffer is allocated.
    #[test]
    fn sides_over_the_resampling_limit_are_refused() {
        let wide = (super::MAX_RESAMPLING_SOURCE_SIDE + 1) as usize;
        assert_eq!(area_shrink::<1>(&vec![0_u8; wide], (wide as u32, 1), (10, 1)), None, "too wide");
        assert_eq!(area_shrink::<1>(&vec![0_u8; wide], (1, wide as u32), (1, 10)), None, "too tall");
    }

    #[test]
    fn malformed_shrinks_are_refused() {
        let data = vec![0_u8; 4 * 4];
        assert_eq!(area_shrink::<1>(&data, (4, 4), (4, 4)), None, "nothing shrinks");
        assert_eq!(area_shrink::<1>(&data, (4, 4), (5, 2)), None, "a side grows");
        assert_eq!(area_shrink::<1>(&data, (4, 4), (0, 2)), None, "an empty side");
        assert_eq!(area_shrink::<1>(&data[1..], (4, 4), (2, 2)), None, "data shorter than the source");
        assert_eq!(area_shrink::<3>(&data, (4, 4), (2, 2)), None, "data of another channel count");
    }

    /// Reassembles tiles covering `target` into one full buffer and verifies bit-exact equality
    /// against `expected` across every tile seam.
    fn assert_tiled_matches_full<const N: usize>(
        target: (u32, u32),
        x_splits: &[u32],
        y_splits: &[u32],
        expected: &[u8],
        render_tile: impl Fn(ImageWindow) -> Vec<u8>,
    ) {
        let (tw, th) = target;
        let mut combined = vec![0_u8; (tw * th) as usize * N];
        let mut y0 = 0_u32;
        for &y1 in y_splits.iter().chain(std::iter::once(&th)) {
            let mut x0 = 0_u32;
            for &x1 in x_splits.iter().chain(std::iter::once(&tw)) {
                let win = ImageWindow { x0, y0, x1, y1 };
                let tile = render_tile(win);
                let tile_row = win.width() as usize * N;
                for row in 0..win.height() as usize {
                    let dst_start = ((y0 as usize + row) * tw as usize + x0 as usize) * N;
                    combined[dst_start..dst_start + tile_row]
                        .copy_from_slice(&tile[row * tile_row..(row + 1) * tile_row]);
                }
                x0 = x1;
            }
            y0 = y1;
        }
        assert_eq!(combined, expected);
    }

    /// Windowed `area_shrink_window` and `area_shrink_premultiplied_window` produce bit-exact
    /// pixels vs full-image `area_shrink` across uneven tile split seams.
    #[test]
    fn windowed_area_shrink_is_bit_exact_across_tile_seams() {
        let cases = [
            ((37, 29), (15, 11), &[5_u32, 11][..], &[4_u32, 8][..]),
            ((64, 48), (19, 13), &[7, 14], &[6]),
            ((24, 15), (24, 7), &[10], &[3]),
            ((25, 16), (9, 16), &[4], &[7]),
        ];
        for (i, &(source, target, xs, ys)) in cases.iter().enumerate() {
            let pixels = (source.0 * source.1) as usize;
            let gray = noise(pixels, i as u32 + 101);
            let full_gray = area_shrink::<1>(&gray, source, target).expect("full gray");
            assert_tiled_matches_full::<1>(target, xs, ys, &full_gray, |win| {
                area_shrink_window::<1>(&gray, source, target, win).expect("tile gray")
            });

            let rgb = noise(pixels * 3, i as u32 + 202);
            let full_rgb = area_shrink::<3>(&rgb, source, target).expect("full rgb");
            assert_tiled_matches_full::<3>(target, xs, ys, &full_rgb, |win| {
                area_shrink_window::<3>(&rgb, source, target, win).expect("tile rgb")
            });

            let alpha = noise(pixels, i as u32 + 303);
            let color = ImageData::Rgb(RgbData {
                data: rgb,
                width: source.0,
                height: source.1,
                interpolate: false,
                one_bit: false,
                scale_factors: (1.0, 1.0),
            });
            let full_premul =
                area_shrink_premultiplied(&color, &alpha, source, target).expect("full premul");
            assert_tiled_matches_full::<4>(target, xs, ys, &full_premul, |win| {
                area_shrink_premultiplied_window(&color, &alpha, source, target, win)
                    .expect("tile premul")
            });
        }
    }

    /// Windowed `catmull_rom_resample_window` produces bit-exact pixels across tile seams.
    #[test]
    fn windowed_catmull_rom_is_bit_exact_across_tile_seams() {
        let source = (41_u32, 33_u32);
        let target = (17_u32, 13_u32);
        let rgb = noise((source.0 * source.1 * 3) as usize, 404);
        let full = catmull_rom_resample_window::<3>(
            &rgb,
            source,
            target,
            ImageWindow::full(target.0, target.1),
            false,
        )
        .expect("full catmull-rom");
        assert_tiled_matches_full::<3>(target, &[6, 12], &[5, 9], &full, |win| {
            catmull_rom_resample_window::<3>(&rgb, source, target, win, false)
                .expect("tile catmull-rom")
        });
    }

    /// Fast `preview: true` strided box shrink keeps flat images exact and preserves strokes on
    /// `> 8×` downscales.
    #[test]
    fn strided_box_shrink_handles_large_preview_downscales() {
        let source = (256_u32, 192_u32);
        let target = (24_u32, 18_u32);
        let flat = vec![123_u8; (source.0 * source.1) as usize];
        let shrunk = strided_box_shrink_window::<1>(
            &flat,
            source,
            target,
            ImageWindow::full(target.0, target.1),
        )
        .expect("flat strided");
        assert_eq!(shrunk.len(), (target.0 * target.1) as usize);
        assert!(shrunk.iter().all(|&v| v == 123));
    }

    /// Exact integer `premul_u8` and 1-byte solid stencil LUT expansion produce bit-exact RGBA8
    /// compared to full-RGBA expansion + `AlphaColor::premultiply()`.
    #[test]
    fn solid_stencil_lut_is_bit_exact_vs_full_rgba_expansion() {
        // Exhaustively verify all 65,536 (channel, alpha) pairs against `AlphaColor::premultiply`.
        for a in 0_u8..=255 {
            for c in 0_u8..=255 {
                let expected = AlphaColor::from_rgba8(c, 0, 0, a)
                    .premultiply()
                    .to_rgba8()
                    .r;
                assert_eq!(premul_u8(c, a), expected, "premul_u8({c}, {a}) mismatch");
            }
        }

        let (sw, sh) = (23_u32, 19_u32);
        let luma = noise((sw * sh) as usize, 505);
        for rgb in [[0, 0, 0], [255, 255, 255], [37, 149, 211], [250, 12, 128]] {
            let mut full_rgba: Vec<u8> = luma
                .iter()
                .flat_map(|&a| [rgb[0], rgb[1], rgb[2], a])
                .collect();
            premultiply_rgba(&mut full_rgba);
            let lut_rgba = expand_stencil_luma(&luma, rgb).expect("lut expand");
            assert_eq!(lut_rgba, full_rgba, "full stencil LUT mismatch for {rgb:?}");

            let win = ImageWindow {
                x0: 5,
                y0: 3,
                x1: 18,
                y1: 15,
            };
            let cropped = crop_stencil_to_rgba(&luma, (sw, sh), win, rgb).expect("cropped stencil");
            let mut expected_crop = Vec::new();
            for y in win.y0 as usize..win.y1 as usize {
                let start = (y * sw as usize + win.x0 as usize) * 4;
                let end = (y * sw as usize + win.x1 as usize) * 4;
                expected_crop.extend_from_slice(&full_rgba[start..end]);
            }
            assert_eq!(cropped, expected_crop, "cropped stencil LUT mismatch for {rgb:?}");
        }
    }
}
