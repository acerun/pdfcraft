use crate::context::Context;
use crate::device::Device;
use crate::font::Glyph;
use crate::interpret::path::get_paint;
use crate::interpret::state::TextStateFont;
use crate::{GlyphDrawMode, Paint};
use hayro_syntax::object;
use hayro_syntax::page::Resources;
use kurbo::Affine;

pub(crate) fn show_text_string<'a>(
    ctx: &mut Context<'a>,
    device: &mut impl Device<'a>,
    resources: &Resources<'a>,
    text: &object::String<'_>,
) {
    show_text_run(ctx, |ctx, pass| {
        let mut outline_state = None;
        show_string_pass(ctx, device, resources, text, pass, &mut outline_state);
    });
}

pub(crate) fn show_text_array<'a>(
    ctx: &mut Context<'a>,
    device: &mut impl Device<'a>,
    resources: &Resources<'a>,
    text: &object::Array<'_>,
) {
    show_text_run(ctx, |ctx, pass| {
        let mut outline_state = None;
        for item in text.iter::<object::Object<'_>>() {
            match item {
                object::Object::Number(number) => {
                    ctx.get_mut().text_state.apply_adjustment(number.as_f32());
                }
                object::Object::String(text) => {
                    show_string_pass(ctx, device, resources, &text, pass, &mut outline_state);
                }
                _ => {}
            }
        }
    });
}

#[derive(Clone, Copy)]
enum TextPass {
    All,
    Fill,
    Stroke,
}

/// Loop-invariant graphics state resolved once per non-Type3 text run (`Tj` / `TJ`) instead of
/// once per glyph.
struct OutlineRunState<'a> {
    ctm: Affine,
    render_mode: TextRenderingMode,
    fill_paint: Option<Paint<'a>>,
    stroke_paint: Option<Paint<'a>>,
    stroke_mode: Option<GlyphDrawMode>,
}

impl<'a> OutlineRunState<'a> {
    fn prepare(ctx: &Context<'a>, device: &mut impl Device<'a>, pass: TextPass) -> Self {
        device.set_soft_mask(ctx.get().graphics_state.soft_mask.clone());
        device.set_blend_mode(ctx.get().graphics_state.blend_mode);
        // Craft patch (flatten): tell the device the overprint parameters.
        crate::interpret::path::set_overprint(ctx, device);

        let render_mode = match (ctx.get().text_state.render_mode, pass) {
            (TextRenderingMode::FillAndStrokeAndClip, TextPass::Fill) => {
                TextRenderingMode::FillAndClip
            }
            (_, TextPass::Fill) => TextRenderingMode::Fill,
            (_, TextPass::Stroke) => TextRenderingMode::Stroke,
            (mode, TextPass::All) => mode,
        };

        let needs_fill = matches!(
            render_mode,
            TextRenderingMode::Fill
                | TextRenderingMode::FillStroke
                | TextRenderingMode::Invisible
                | TextRenderingMode::Clip
                | TextRenderingMode::FillAndClip
                | TextRenderingMode::FillAndStrokeAndClip
        );
        let needs_stroke = matches!(
            render_mode,
            TextRenderingMode::Stroke
                | TextRenderingMode::FillStroke
                | TextRenderingMode::StrokeAndClip
                | TextRenderingMode::FillAndStrokeAndClip
        );

        Self {
            ctm: ctx.get().ctm,
            render_mode,
            fill_paint: needs_fill.then(|| get_paint(ctx, false)),
            stroke_paint: needs_stroke.then(|| get_paint(ctx, true)),
            stroke_mode: needs_stroke.then(|| GlyphDrawMode::Stroke(ctx.stroke_props())),
        }
    }
}

/// Fill the entire text-showing operation before stroking it, including all strings in TJ.
/// Replaying the source avoids an input-sized vector of positioned glyphs. Only the text
/// matrix advances while reading these operands; clipping paths from the first pass remain.
fn show_text_run<'a>(ctx: &mut Context<'a>, mut draw: impl FnMut(&mut Context<'a>, TextPass)) {
    if matches!(
        ctx.get().text_state.render_mode,
        TextRenderingMode::FillStroke | TextRenderingMode::FillAndStrokeAndClip
    ) {
        let start = ctx.get().text_state.text_matrix;
        draw(ctx, TextPass::Fill);
        let end = ctx.get().text_state.text_matrix;
        ctx.get_mut().text_state.text_matrix = start;
        draw(ctx, TextPass::Stroke);
        ctx.get_mut().text_state.text_matrix = end;
    } else {
        draw(ctx, TextPass::All);
    }
}

fn show_string_pass<'a>(
    ctx: &mut Context<'a>,
    device: &mut impl Device<'a>,
    resources: &Resources<'a>,
    text: &object::String<'_>,
    pass: TextPass,
    outline_state: &mut Option<OutlineRunState<'a>>,
) {
    let Some(font) = ctx.get().text_state.font.clone() else {
        warn!("tried to show text without active font");

        return;
    };

    let bytes = text.as_bytes();

    // In case we have a fallback font (which occurs if either no font was set at all
    // in the content stream, or an invalid one), we only want to show the glyphs
    // using Helvetica if the bytes are actually valid ASCII.
    let show_glyphs = ctx.ocg_state.is_visible()
        && !(ctx.settings.hide_watermarks && is_diagonal_watermark_text(ctx))
        && (matches!(font, TextStateFont::Font(_))
            || (matches!(font, TextStateFont::Fallback(_)) && bytes.is_ascii()));

    let mut cur_idx = 0;

    while cur_idx < bytes.len() {
        let (code, adv) = font.read_code(bytes, cur_idx);
        cur_idx += adv;

        if show_glyphs {
            let (glyph, glyph_transform) = font.get_glyph(
                font.map_code(code),
                code,
                ctx,
                resources,
                font.origin_displacement(code),
            );
            match &glyph {
                Glyph::Outline(_) => {
                    let state = outline_state
                        .get_or_insert_with(|| OutlineRunState::prepare(ctx, device, pass));
                    draw_outline_glyph(ctx, device, &glyph, glyph_transform, state);
                }
                Glyph::Type3(_) => {
                    show_type3_glyph(ctx, device, &glyph, glyph_transform, pass);
                }
            }
        }

        ctx.get_mut().text_state.apply_code_advance(code, adv);
    }
}

pub(crate) fn next_line(ctx: &mut Context<'_>, tx: f64, ty: f64) {
    let new_matrix = ctx.get_mut().text_state.text_line_matrix * Affine::translate((tx, ty));
    ctx.get_mut().text_state.text_line_matrix = new_matrix;
    ctx.get_mut().text_state.text_matrix = new_matrix;
}

fn draw_outline_glyph<'a>(
    ctx: &mut Context<'a>,
    device: &mut impl Device<'a>,
    glyph: &Glyph<'a>,
    glyph_transform: Affine,
    state: &OutlineRunState<'a>,
) {
    let clips = matches!(
        state.render_mode,
        TextRenderingMode::Clip
            | TextRenderingMode::FillAndClip
            | TextRenderingMode::StrokeAndClip
            | TextRenderingMode::FillAndStrokeAndClip
    );
    if clips {
        clip_glyph(ctx, glyph, glyph_transform);
    }

    match state.render_mode {
        TextRenderingMode::Fill | TextRenderingMode::FillAndClip => {
            if let Some(paint) = &state.fill_paint {
                device.draw_glyph(
                    glyph,
                    state.ctm,
                    glyph_transform,
                    paint,
                    &GlyphDrawMode::Fill,
                );
            }
        }
        TextRenderingMode::Stroke | TextRenderingMode::StrokeAndClip => {
            if let (Some(paint), Some(mode)) = (&state.stroke_paint, &state.stroke_mode) {
                device.draw_glyph(glyph, state.ctm, glyph_transform, paint, mode);
            }
        }
        TextRenderingMode::FillStroke | TextRenderingMode::FillAndStrokeAndClip => {
            if let Some(paint) = &state.fill_paint {
                device.draw_glyph(
                    glyph,
                    state.ctm,
                    glyph_transform,
                    paint,
                    &GlyphDrawMode::Fill,
                );
            }
            if let (Some(paint), Some(mode)) = (&state.stroke_paint, &state.stroke_mode) {
                device.draw_glyph(glyph, state.ctm, glyph_transform, paint, mode);
            }
        }
        TextRenderingMode::Invisible => {
            // Still call draw_glyph for invisible text, so that it can
            // for example be used for text extraction.
            if let Some(paint) = &state.fill_paint {
                device.draw_glyph(
                    glyph,
                    state.ctm,
                    glyph_transform,
                    paint,
                    &GlyphDrawMode::Invisible,
                );
            }
        }
        TextRenderingMode::Clip => {
            // PdfCraft patch (#3116): report clipping text separately from invisible OCR text.
            // Extraction filters must retain text that is filled through its
            // clipping path without rendering devices drawing it directly.
            if let Some(paint) = &state.fill_paint {
                device.draw_glyph(
                    glyph,
                    state.ctm,
                    glyph_transform,
                    paint,
                    &GlyphDrawMode::Clip,
                );
            }
        }
    }
}

fn show_type3_glyph<'a>(
    ctx: &mut Context<'a>,
    device: &mut impl Device<'a>,
    glyph: &Glyph<'a>,
    glyph_transform: Affine,
    pass: TextPass,
) {
    if !ctx.ocg_state.is_visible() {
        return;
    }

    // Type 3 procedures paint themselves and ignore fill/stroke modes. Keep the existing
    // single-paint behavior when an outline run requires a second, stroke-only pass.
    if matches!(pass, TextPass::Stroke) {
        return;
    }

    device.set_soft_mask(ctx.get().graphics_state.soft_mask.clone());
    device.set_blend_mode(ctx.get().graphics_state.blend_mode);
    // Craft patch (flatten): tell the device the overprint parameters.
    crate::interpret::path::set_overprint(ctx, device);

    // PdfCraft patch: only mode 3 has any effect on text in a Type 3 font (ISO 32000-1
    // 9.3.6). Stroking ran the glyph procedure a second time, so `2 Tr` made bitmap fonts
    // look bold, and the clip modes have no outline to clip with.
    let draw_mode = match ctx.get().text_state.render_mode {
        TextRenderingMode::Invisible => GlyphDrawMode::Invisible,
        _ => GlyphDrawMode::Fill,
    };
    device.draw_glyph(
        glyph,
        ctx.get().ctm,
        glyph_transform,
        &get_paint(ctx, false),
        &draw_mode,
    );
}

pub(crate) fn clip_glyph(context: &mut Context<'_>, glyph: &Glyph<'_>, transform: Affine) {
    // Only actual glyph outlines contribute to the accumulated text clip.
    match glyph {
        Glyph::Outline(o) => {
            let outline = (context.get().ctm * transform) * o.outline();
            let has_outline = outline.segments().next().is_some();

            if has_outline {
                context.text_clip.path.extend(outline);
            }
        }
        Glyph::Type3(_) => {
            warn!("text rendering mode clip not implemented for shape glyphs");
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum TextRenderingMode {
    #[default]
    Fill,
    Stroke,
    FillStroke,
    Invisible,
    FillAndClip,
    StrokeAndClip,
    FillAndStrokeAndClip,
    Clip,
}

/// PdfCraft patch: detect untagged diagonal translucent or light-tinted watermark text
/// (e.g. corporate DLP / Word / ReportLab diagonal page watermarks) while preserving
/// axis-aligned body text, 90° vertical table headers, invisible OCR text layers, and
/// dark or small diagram labels.
fn is_diagonal_watermark_text(ctx: &Context<'_>) -> bool {
    let state = ctx.get();
    let render_mode = state.text_state.render_mode;
    if matches!(render_mode, TextRenderingMode::Invisible) {
        return false;
    }

    let total = state.ctm * state.text_state.full_transform();
    let [a, b, c, d, _, _] = total.as_coeffs();
    let x_len = a.hypot(b);
    if !x_len.is_finite() || x_len <= 1e-6 {
        return false;
    }
    let cos = (a / x_len).abs();
    let sin = (b / x_len).abs();
    if cos <= 0.15 || sin <= 0.15 {
        return false;
    }

    let [ra, rb, _, _, _, _] = ctx.page_root_transform().as_coeffs();
    let root_scale = ra.hypot(rb).max(1e-6);
    let font_size_pt = c.hypot(d) / root_scale;
    if !font_size_pt.is_finite() || font_size_pt < 14.0 {
        return false;
    }

    let is_stroke = matches!(
        render_mode,
        TextRenderingMode::Stroke | TextRenderingMode::StrokeAndClip
    );
    let gs_alpha = if is_stroke {
        state.graphics_state.stroke_alpha
    } else {
        state.graphics_state.non_stroke_alpha
    };
    if gs_alpha * ctx.group_alpha < 0.72 {
        return true;
    }

    match get_paint(ctx, is_stroke) {
        Paint::Color(color) => {
            let [r, g, b, a] = color.to_rgba().components();
            if a * ctx.group_alpha < 0.72 {
                return true;
            }
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let chroma = max_c - min_c;
            (luma >= 0.58 && chroma <= 0.25)
                || (luma >= 0.62 && min_c >= 0.45)
                || (font_size_pt >= 36.0 && luma >= 0.48)
        }
        Paint::Pattern(_) => false,
    }
}
