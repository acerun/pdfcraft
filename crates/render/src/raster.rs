//! Background page rasterization.
//!
//! A `RenderPool` parses lazily once and shares that immutable parser between workers. Render
//! caches stay worker-local. Requests carry a caller tag that is echoed back.
//!
//! **Robustness:** every page render runs under `catch_unwind`. A panic inside the renderer on a
//! malformed page yields an error and permanently retires the pool's shared parser generation.
//! Workers discard its caches/results and fall back to private parsers. There is no shared
//! rebuild loop, and a timed-out shared initialization is never started again in that pool.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, sync_channel};

#[cfg(test)]
mod radial_softmask_tests;
mod work_queue;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use work_queue::{ResultReceiver, WorkQueue};

use craft_pdf::interpret::font::{FontData, FontQuery};
use craft_pdf::interpret::hayro_cmap::CidFamily;
use craft_pdf::interpret::{ExtendedWarning, InterpreterCache, InterpreterSettings, InterpreterWarning, SharedDecodeCache};
use craft_pdf::raster::{self as shared_raster, Options as RasterOptions, RenderCache};
use craft_pdf::syntax::Pdf;
#[cfg(test)]
use hayro::vello_cpu::color::palette::css::WHITE;
#[cfg(test)]
use hayro::{RenderSettings, render_into};

use crate::parsed::ParsedPdf;
use crate::{Pixels, ReadingColors};

mod pool;
pub mod runtime;

use pool::lock;
#[cfg(test)]
use pool::{BusyPublishGate, ParseGate, ParserState, PoolParser, RenderGate, Shared, same_request, worker, worker_settings};
pub use pool::{RenderPool, Retiring};

/// Monotonic-ish timer that is safe on wasm32 (where `std::time::Instant` panics).
#[derive(Clone, Copy)]
struct Stopwatch(#[cfg(not(target_arch = "wasm32"))] std::time::Instant);

impl Stopwatch {
    fn start() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        return Self(std::time::Instant::now());
        #[cfg(target_arch = "wasm32")]
        return Self();
    }
    fn millis(self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        return self.0.elapsed().as_millis() as u32;
        #[cfg(target_arch = "wasm32")]
        return 0;
    }
}

/// Per-document rendering configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderConfig {
    /// User or owner password for encrypted documents.
    pub password: Option<Arc<str>>,
    /// Layer (optional content group) visibility overrides: (object number, generation, visible).
    pub layers: Arc<Vec<(i32, i32, bool)>>,
    /// View ▸ Hide all comments: markup annotations aren't drawn (fields and links still are).
    pub hide_comments: bool,
    /// View ▸ Show watermarks (off = hidden): omit PDF watermarks from rendering and text
    /// extraction so copying and searching body text is unobstructed.
    pub hide_watermarks: bool,
    /// Annotations shown or hidden for viewing in place of their Hidden and NoView flags (object
    /// number, generation, shown): fields a document's page actions and timers showed or hid
    /// (an animation's frames). Display only; the document never changes.
    pub annotations: Arc<Vec<(i32, i32, bool)>>,
    /// Annotations drawn with a form XObject as their normal appearance (object number and
    /// generation of the annotation, then of the form): push buttons a document's page actions
    /// and timers gave another icon (`buttonSetIcon`, an animation's frames). Display only; the
    /// document never changes.
    pub appearances: Arc<Vec<(i32, i32, i32, i32)>>,
    /// Refuse a whole-page raster that would be reduced by the renderer's hard size caps.
    /// Tiled requests remain available for pages that exceed those caps. Both modes refuse
    /// a raster whose rounded integer dimensions exceed the final pixel-allocation budget.
    pub reject_oversize: bool,
    /// View ▸ Reading colours: solid text and line-art paints are remapped for readability and
    /// the page clears to the setting's background. Display only; the document never changes.
    pub reading_colors: ReadingColors,
    /// The page clears to transparent instead of white (or the reading background): for a page
    /// holding only what is laid over another raster, such as a comment while it is dragged.
    pub transparent: bool,
    /// Draw a CID font of an Adobe CJK collection that the PDF does not embed with one face already
    /// installed on this machine (see `system_font`). Off by default and on only for on-screen
    /// viewer and preview rasters: exports, printing and OCR render without it, so nothing drawn with an
    /// installed font is saved or printed (licences.md; docs/development.md "Fonts and attribution").
    pub system_fonts: bool,
    /// The render is output for printing (print as image): the configuration's auto state for
    /// the View event (ISO 32000-2 §8.11.4.4) is not applied, since printing is not viewing.
    pub for_print: bool,
    /// Steps of JBIG2 decoding a render may take across the page's images, instead of the usual
    /// `hayro_syntax::MAX_PAGE_JBIG2_WORK`. Those past it aren't drawn, like an image that can't
    /// be decoded.
    pub jbig2_work: Option<u64>,
    /// Layer visibility overrides for print-preview rasters ([`PRINT_TAG`]), when the document
    /// prints its layers differently from how they are shown (the Print event's auto state, ISO
    /// 32000-2 §8.11.4.4): the preview shows the page as it prints. `None`: previews use `layers`.
    pub print_layers: Option<Arc<Vec<(i32, i32, bool)>>>,
}

impl RenderConfig {
    /// This configuration for a raster that is only shown on screen (the viewer, Combine
    /// thumbnails, figure previews): installed CJK faces may draw fonts the PDF doesn't embed.
    /// Never use it for anything that can be saved, printed, recognised or returned to an agent
    /// (licences.md; docs/development.md "Fonts and attribution").
    #[must_use]
    pub fn on_screen(self) -> Self {
        Self { system_fonts: true, ..self }
    }

    /// Build interpreter settings with layer and comment preferences and a font resolver that
    /// tries bundled Japanese faces, then opt-in installed CJK faces, then standard substitutes.
    /// Passwords belong to parser construction; request-specific preview overrides are applied
    /// by `render_page`, which also preserves the caller's warning and cancellation hooks.
    fn settings(&self) -> InterpreterSettings {
        let defaults = InterpreterSettings::default();
        let standard = defaults.font_resolver.clone();
        let system_fonts = self.system_fonts;
        InterpreterSettings {
            ocg_overrides: self.layers.clone(),
            view_auto_state: !self.for_print,
            hide_comments: self.hide_comments,
            hide_watermarks: self.hide_watermarks,
            annotation_overrides: self.annotations.clone(),
            appearance_overrides: self.appearances.clone(),
            font_resolver: Arc::new(move |query| {
                japanese_fallback(query).or_else(|| system_fonts.then(|| system_fallback(query)).flatten()).or_else(|| standard(query))
            }),
            jbig2_work: self.jbig2_work.unwrap_or(defaults.jbig2_work),
            ..defaults
        }
    }
}

/// A Japanese face from craft-fonts for a CID font of the Adobe-Japan1 collection that the PDF
/// doesn't embed (`HeiseiMin-W3`, `KozGoPro-Medium`, …). hayro's own substitutes for fonts that
/// aren't embedded are the Latin standard 14, so such text drew nothing. `None` for every other
/// font, and when PdfCraft was built without craft-fonts. Only Japanese: no other CJK face is
/// embedded whole.
fn japanese_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    if f.character_collection.as_ref()?.family != CidFamily::AdobeJapan1 {
        return None;
    }
    let face = match japanese_face(f.post_script_name.as_deref().unwrap_or_default(), f.is_serif, f.is_bold || f.font_weight >= 600) {
        // BIZ UDMincho before the document face (Shippori Mincho): it covers half-width katakana
        // (U+FF61–U+FF9F), which Shippori Mincho lacks, and a character the substitute lacks is
        // drawn as .notdef.
        JapaneseFace::Mincho => pdfcraft_fonts::ui_japanese_fonts()
            .into_iter()
            .find(|c| c.family == "BIZ UDMincho" && c.style == "Regular")
            .or_else(pdfcraft_fonts::document_japanese_font),
        JapaneseFace::Gothic { bold } => {
            let faces = pdfcraft_fonts::ui_japanese_fonts();
            let style = if bold { "Bold" } else { "Regular" };
            faces.iter().find(|c| c.family == "BIZ UDPGothic" && c.style == style).or(faces.first()).copied()
        }
    }?;
    Some((Arc::new(face.bytes), 0))
}

/// An installed face for a CID font of an Adobe CJK collection that the PDF doesn't embed and
/// craft-fonts has no face for (Traditional and Simplified Chinese, Korean, and Japanese in a
/// build without craft-fonts). `None` for every other font.
fn system_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    crate::system_font::fallback(f)
}

#[derive(Debug, PartialEq)]
enum JapaneseFace {
    Mincho,
    Gothic { bold: bool },
}

/// Which kind of Japanese face stands in for the font named `name`: Mincho names (`HeiseiMin`,
/// `KozMin`, `Ryumin`, `MS-Mincho`) a serif Mincho; Gothic names (`…Gothic…`, `HeiseiKakuGo`,
/// `KozGo`, `…Maru…`) a sans Gothic; any other name by the font descriptor's serif flag.
fn japanese_face(name: &str, serif: bool, bold: bool) -> JapaneseFace {
    let name = name.to_ascii_lowercase();
    if name.contains("min") {
        JapaneseFace::Mincho
    } else if ["goth", "kakugo", "kozgo", "kaku", "maru"].iter().any(|k| name.contains(k)) || !serif {
        JapaneseFace::Gothic { bold }
    } else {
        JapaneseFace::Mincho
    }
}

/// Hard cap on a rendered side, to bound memory at extreme zoom levels (tiling arrives in M3.3).
pub const MAX_SIDE: f32 = 8192.0;
/// Hard cap on rendered pixels per page (~64 MP ≈ 256 MB RGBA).
pub const MAX_PIXELS: f32 = 64.0e6;

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RequestKind {
    /// A raster of the page.
    #[default]
    Pixels,
    /// The page's text layer (glyphs with Unicode and boxes); `scale` is ignored.
    Text,
}

/// A region of a scaled page, in device pixels (for tiled rendering of large pages).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RenderRequest {
    pub page: usize,
    pub kind: RequestKind,
    /// Render only this region (device pixels at `scale`, after `extra_rotation`). `None` renders
    /// the whole page.
    pub tile: Option<Tile>,
    /// Device pixels per PDF point.
    pub scale: f32,
    /// Caller-defined tag, echoed back (used for zoom generations / thumbnail vs page).
    pub tag: u64,
    /// Low-detail render for previews (page backdrops, thumbnails): images covering only a
    /// few device pixels are skipped. Never set it for a final render (tiles, whole pages,
    /// print, export): previews may differ by those pixels.
    pub preview: bool,
    /// Extra clockwise view rotation in degrees (`0`, `90`, `180`, or `270`), applied after the
    /// page's own `/Rotate` and before `tile` cropping. Any other value is treated as `0`.
    pub extra_rotation: u16,
}

/// The tag bit of a print-preview raster. Such requests always render the document's true
/// colours, ignoring `RenderConfig::reading_colors`: a preview's job is fidelity to the
/// printout, and the print itself — imposed from the document — is never recoloured.
/// Installed-font fallback is also disabled, matching the output's font policy.
pub const PRINT_TAG: u64 = 1 << 60;

/// The reading colours a request renders with: print previews ([`PRINT_TAG`]) ignore the
/// document's setting and render with reading colours off.
fn request_reading(config: &RenderConfig, req: &RenderRequest) -> ReadingColors {
    if req.tag & PRINT_TAG != 0 { ReadingColors::default() } else { config.reading_colors }
}

/// What a render that panicked or overran the watchdog is remembered by: its page and kind. Not
/// its scale, tile or tag: the canvas tags every zoom level and tile anew, so a wider key would
/// let one pathological page tie up a worker for the full watchdog limit per zoom and per tile
/// (exhausting worker replacements) and re-parse the document for every new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RequestFailureKey {
    page: usize,
    kind: RequestKind,
}

impl From<RenderRequest> for RequestFailureKey {
    fn from(req: RenderRequest) -> Self {
        Self { page: req.page, kind: req.kind }
    }
}

/// Outcome status of a render request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderStatus {
    #[default]
    Ok,
    Cancelled,
    TimedOut,
    Failed,
}

#[derive(Debug)]
pub struct RenderedPage {
    pub request: RenderRequest,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major. Empty when `error` is set or `status != RenderStatus::Ok`.
    pub rgba: Pixels,
    /// Why the page could not be rendered (renderer panic, empty page box, …).
    pub error: Option<String>,
    /// Outcome status of the request (`Ok`, `Cancelled`, `TimedOut`, or `Failed`).
    pub status: RenderStatus,
    /// For `RequestKind::Text`.
    pub text: Option<Arc<crate::text::PageText>>,
    /// Non-fatal conditions that made the result partial or otherwise noteworthy.
    pub warnings: Vec<RenderWarning>,
    pub millis: u32,
}

impl RenderedPage {
    pub(crate) fn cancelled(request: RenderRequest, millis: u32, warnings: Vec<RenderWarning>) -> Self {
        Self { request, width: 0, height: 0, rgba: Pixels::default(), error: None, status: RenderStatus::Cancelled, text: None, warnings, millis }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn timed_out(request: RenderRequest, error: String) -> Self {
        Self {
            request,
            width: 0,
            height: 0,
            rgba: Pixels::default(),
            error: Some(error),
            status: RenderStatus::TimedOut,
            text: None,
            warnings: Vec::new(),
            millis: 0,
        }
    }

    pub(crate) fn failed(request: RenderRequest, error: String, millis: u32, warnings: Vec<RenderWarning>) -> Self {
        Self { request, width: 0, height: 0, rgba: Pixels::default(), error: Some(error), status: RenderStatus::Failed, text: None, warnings, millis }
    }
}

/// A non-fatal condition reported while interpreting a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderWarning {
    /// Content was left out at one of the renderer's limits: content past the page's
    /// decoded-content budget or its JBIG2 allowance, or a picture whose JBIG2 mask is past a
    /// decoder limit.
    ContentTruncated,
    /// A colour could not be computed (a colour space that cannot be read, or a Separation or
    /// DeviceN tint transform that cannot be evaluated) and was painted in a fallback colour.
    ColourFallback,
    /// An image's `/Indexed` colour space is malformed (ISO 32000-2 §8.6.6.3), so the image may be
    /// drawn wrongly or not at all. It is drawn recovered when it can be: indices past a lookup
    /// table shorter than m × (hival + 1) bytes in black, a `hival` past 255 taken as 255, a real
    /// one truncated, or (a `hival` below zero or not a number) the image in DeviceGray. With no
    /// lookup table at all (missing, not a string or a stream, or a stream that does not decode)
    /// it is not drawn. Reported once per page however many images it affects.
    MalformedIndexedImage,
    /// A Type 3 font without the `/Widths` it requires (ISO 32000-2 Table 110) was used; its
    /// glyphs were spaced by the widths their glyph procedures give.
    Type3WidthsMissing,
}

/// Counters for work performed by a renderer or render pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Number of parser construction attempts.
    pub parser_builds: u64,
    /// Number of pixel page interpretations, including tiled requests.
    pub page_interpretations: u64,
    /// Number of render requests accepted for processing.
    pub render_requests: u64,
    /// Number of requests that render only a tile.
    pub tile_requests: u64,
    /// Number of text-layer interpretations.
    pub text_interpretations: u64,
    /// Number of pixel rasterizations.
    pub rasterizations: u64,
}

#[derive(Default)]
struct AtomicRenderStats {
    parser_builds: AtomicU64,
    page_interpretations: AtomicU64,
    render_requests: AtomicU64,
    tile_requests: AtomicU64,
    text_interpretations: AtomicU64,
    rasterizations: AtomicU64,
}

impl AtomicRenderStats {
    fn record_request(&self, req: RenderRequest) {
        self.render_requests.fetch_add(1, Ordering::Relaxed);
        if req.tile.is_some() {
            self.tile_requests.fetch_add(1, Ordering::Relaxed);
        }
        match req.kind {
            RequestKind::Pixels => {
                self.page_interpretations.fetch_add(1, Ordering::Relaxed);
                self.rasterizations.fetch_add(1, Ordering::Relaxed);
            }
            RequestKind::Text => {
                self.text_interpretations.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn record_filtered_text(&self) {
        self.text_interpretations.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> RenderStats {
        RenderStats {
            parser_builds: self.parser_builds.load(Ordering::Relaxed),
            page_interpretations: self.page_interpretations.load(Ordering::Relaxed),
            render_requests: self.render_requests.load(Ordering::Relaxed),
            tile_requests: self.tile_requests.load(Ordering::Relaxed),
            text_interpretations: self.text_interpretations.load(Ordering::Relaxed),
            rasterizations: self.rasterizations.load(Ordering::Relaxed),
        }
    }
}

/// Clamp a requested scale so the output respects `MAX_SIDE` and `MAX_PIXELS`.
pub fn effective_scale(width_pt: f32, height_pt: f32, scale: f32) -> f32 {
    let (w, h) = (width_pt.max(1.0), height_pt.max(1.0));
    let by_side = MAX_SIDE / w.max(h);
    let by_area = (MAX_PIXELS / (w * h)).sqrt();
    // The caps always win: a floor here once let a 934-million-point-wide page (a fuzzed file)
    // render 9 million pixels wide. Only guard against a zero or non-finite scale.
    let capped = scale.min(by_side).min(by_area);
    if capped.is_finite() && capped > 0.0 { capped } else { by_side.min(by_area).max(f32::MIN_POSITIVE) }
}

/// Device pixels that cover `pt` points at `scale`: rounded up, as poppler's `pdftoppm` does, so
/// the last partial row or column of a page is drawn (anti-aliased against the background) rather
/// than cut off. Float noise up to 1/100 px is not rounded up, so 612 pt at 150 dpi stays 1275 px.
/// At least 1; saturates instead of overflowing.
pub fn device_pixels(pt: f32, scale: f32) -> u32 {
    let px = pt * scale - 0.01;
    if px.is_finite() { px.ceil().max(1.0) as u32 } else { 1 }
}

/// Per-variant warm caches bound to one parsed [`Pdf`] lifetime.
///
/// Separating `screen` (with installed CJK fallbacks) from `output` (print previews, exports,
/// OCR) avoids font-cache cross-contamination without cold cache allocations on print previews.
pub(crate) struct VariantCaches<'a> {
    pub(crate) render: RenderCache<'a>,
    pub(crate) text: InterpreterCache<'a>,
}

impl<'a> VariantCaches<'a> {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_shared(SharedDecodeCache::default())
    }

    pub(crate) fn with_shared(shared: SharedDecodeCache) -> Self {
        Self { render: RenderCache::with_shared(shared.clone()), text: InterpreterCache::with_shared(shared) }
    }
}

pub(crate) fn uses_screen_cache(config: &RenderConfig, req: &RenderRequest) -> bool {
    config.system_fonts && (req.tag & PRINT_TAG == 0)
}

/// Internal render outcome distinguishing cancellation from normal failures and panics.
#[derive(Debug)]
pub(crate) enum RenderErr {
    Cancelled,
    Failed { message: String, panicked: bool },
}

fn is_cancelled(settings: &InterpreterSettings) -> bool {
    settings.cancelled.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Render one page with a caller-owned parser and warm variant caches. Panics inside the renderer
/// are caught and reported as `Err(RenderErr::Failed { panicked: true, .. })`.
type Output = (u32, u32, Pixels, Option<Arc<crate::text::PageText>>);

pub(crate) fn render_page<'a>(
    pdf: &'a Pdf,
    caches: &VariantCaches<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
) -> Result<Output, RenderErr> {
    if is_cancelled(settings) {
        return Err(RenderErr::Cancelled);
    }
    // Print previews share the worker's `output` cache variant, and must use the output font
    // policy and the layers as they print (`print_layers`). Keep the caller's cancellation/warning
    // hooks and annotation settings, except what a document's scripts show while it is read
    // (`annotations`, `appearances`), which never prints.
    let print_settings;
    let print = req.tag & PRINT_TAG != 0;
    let print_layers = config.print_layers.as_ref().filter(|_| print);
    let live = !settings.annotation_overrides.is_empty() || !settings.appearance_overrides.is_empty();
    let settings = if print && (config.system_fonts || print_layers.is_some() || live || settings.hide_watermarks) {
        print_settings = InterpreterSettings {
            font_resolver: RenderConfig { system_fonts: false, ..config.clone() }.settings().font_resolver,
            ocg_overrides: print_layers.cloned().unwrap_or_else(|| settings.ocg_overrides.clone()),
            annotation_overrides: Arc::default(),
            appearance_overrides: Arc::default(),
            hide_watermarks: false,
            ..settings.clone()
        };
        &print_settings
    } else {
        settings
    };
    if req.kind == RequestKind::Text {
        return extract_text_output(pdf, &caches.text, settings, req.page);
    }
    render_pixel_output(pdf, &caches.render, settings, config, req)
}

fn extract_text_output<'a>(pdf: &'a Pdf, cache: &InterpreterCache<'a>, settings: &InterpreterSettings, page: usize) -> Result<Output, RenderErr> {
    match catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_with_cache(pdf, page, cache, settings, crate::text::TextFilter::default()))) {
        Ok(Ok(t)) => Ok((0, 0, Pixels::default(), Some(Arc::new(t)))),
        Ok(Err(crate::text::ExtractError::Cancelled)) => Err(RenderErr::Cancelled),
        Ok(Err(crate::text::ExtractError::MissingPage)) => {
            Err(RenderErr::Failed { message: format!("page {} does not exist", page.saturating_add(1)), panicked: false })
        }
        Ok(Err(crate::text::ExtractError::Failed(message))) => Err(RenderErr::Failed { message, panicked: false }),
        Err(panic) => Err(RenderErr::Failed {
            message: format!("text extraction crashed on page {}: {}", page.saturating_add(1), panic_message(&panic)),
            panicked: true,
        }),
    }
}

fn normalize_extra_rotation(degrees: u16) -> u16 {
    match degrees % 360 {
        90 => 90,
        180 => 180,
        270 => 270,
        _ => 0,
    }
}

fn raster_options(config: &RenderConfig, req: RenderRequest, reading: ReadingColors, w: f32, h: f32) -> Result<RasterOptions, RenderErr> {
    // Reading colours: the page clears to the setting's background, and solid text and
    // line-art paints are remapped (images and patterns never are). Off renders as before.
    let (background, color_replacement) = match reading.params {
        Some(p) => ([p.background[0], p.background[1], p.background[2], 255], Some(shared_raster::ColorReplacement::from(p))),
        None => ([255; 4], None),
    };
    let background = if config.transparent { [0; 4] } else { background };
    let extra_rotation = normalize_extra_rotation(req.extra_rotation);
    match req.tile {
        // Tiles are bounded by construction, so the page itself may be arbitrarily large.
        // Tile coordinates are in device pixels of the scaled, rotated page.
        Some(t) => {
            let scale = req.scale.clamp(0.01, 400.0);
            let (tw, th) = (t.w.clamp(1, 4096), t.h.clamp(1, 4096));
            Ok(RasterOptions {
                scale: [scale, scale],
                size: Some([tw, th]),
                offset: [t.x as f32, t.y as f32],
                background,
                color_replacement,
                extra_rotation,
                ..Default::default()
            })
        }
        None => {
            let (rw, rh) = if extra_rotation % 180 == 90 { (h, w) } else { (w, h) };
            let scale = effective_scale(rw, rh, req.scale);
            if config.reject_oversize && (!(req.scale.is_finite() && req.scale > 0.0) || req.scale > scale) {
                return Err(RenderErr::Failed {
                    message: format!(
                        "requested page {} raster scale {req_scale} exceeds renderer limits (maximum scale {scale})",
                        req.page.saturating_add(1),
                        req_scale = req.scale
                    ),
                    panicked: false,
                });
            }
            // hayro floors the size when none is given, losing the partial edge pixels. The
            // scale keeps each side within MAX_SIDE (give or take float noise), so it fits u32.
            let side = |pt: f32| device_pixels(pt, scale).min(MAX_SIDE as u32);
            Ok(RasterOptions {
                scale: [scale, scale],
                size: Some([side(rw), side(rh)]),
                offset: [0.0, 0.0],
                background,
                color_replacement,
                extra_rotation,
                ..Default::default()
            })
        }
    }
}

fn map_dimensions_error(error: shared_raster::Error, options: &RasterOptions, page: usize) -> RenderErr {
    match error {
        shared_raster::Error::OutputLimit => {
            let [rw, rh] = options.size.unwrap_or([0, 0]);
            RenderErr::Failed {
                message: format!("page {} raster size {rw}x{rh} exceeds renderer pixel limit", page.saturating_add(1)),
                panicked: false,
            }
        }
        other => RenderErr::Failed { message: other.to_string(), panicked: false },
    }
}

fn render_pixel_output<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
) -> Result<Output, RenderErr> {
    let reading = request_reading(config, &req);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let pages = pdf.pages();
        let page = pages
            .get(req.page)
            .ok_or_else(|| RenderErr::Failed { message: format!("page {} does not exist", req.page.saturating_add(1)), panicked: false })?;
        let (w, h) = page.render_dimensions();
        if !(w.is_finite() && h.is_finite()) || w < 0.5 || h < 0.5 {
            return Err(RenderErr::Failed {
                message: format!("page {} has an empty or invalid page box ({w}×{h} pt)", req.page.saturating_add(1)),
                panicked: false,
            });
        }
        let options = raster_options(config, req, reading, w, h)?;
        // Rendered straight into a buffer of whole pixels, which the GUI takes over as is.
        let [w, h] = shared_raster::dimensions(page, &options).map_err(|error| map_dimensions_error(error, &options, req.page))?;
        let (pw, ph) = (
            usize::try_from(w)
                .map_err(|_| RenderErr::Failed { message: format!("page {} is too large to render", req.page.saturating_add(1)), panicked: false })?,
            usize::try_from(h)
                .map_err(|_| RenderErr::Failed { message: format!("page {} is too large to render", req.page.saturating_add(1)), panicked: false })?,
        );
        if is_cancelled(settings) {
            return Err(RenderErr::Cancelled);
        }
        let mut pixels = Pixels::zeroed(pw, ph)
            .ok_or_else(|| RenderErr::Failed { message: format!("page {} is too large to render", req.page.saturating_add(1)), panicked: false })?;
        // Previews render at low detail (tiny images are skipped); finals always draw all.
        let mut preview_settings = settings.clone();
        preview_settings.preview = req.preview;
        // A print preview shows what prints, and printing is not the View event.
        preview_settings.view_auto_state &= req.tag & PRINT_TAG == 0;
        shared_raster::render_into(page, cache, &preview_settings, &options, pixels.bytes_mut()).map_err(|error| match error {
            shared_raster::Error::Cancelled => RenderErr::Cancelled,
            shared_raster::Error::BackendPanic => {
                RenderErr::Failed { message: format!("renderer crashed on page {}", req.page.saturating_add(1)), panicked: true }
            }
            other => RenderErr::Failed { message: other.to_string(), panicked: false },
        })?;
        Ok((w, h, pixels, None))
    }));
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(panic) => Err(RenderErr::Failed {
            message: format!("renderer crashed on page {}: {}", req.page.saturating_add(1), panic_message(&panic)),
            panicked: true,
        }),
    }
}

fn finish(req: RenderRequest, start: Stopwatch, r: Result<Output, RenderErr>, warnings: Vec<RenderWarning>) -> RenderedPage {
    let millis = start.millis();
    match r {
        Ok((width, height, rgba, text)) => {
            RenderedPage { request: req, width, height, rgba, error: None, status: RenderStatus::Ok, text, warnings, millis }
        }
        Err(RenderErr::Cancelled) => RenderedPage::cancelled(req, millis, warnings),
        Err(RenderErr::Failed { message, .. }) => RenderedPage::failed(req, message, millis, warnings),
    }
}

fn request_settings(
    settings: &InterpreterSettings,
    warnings: Arc<Mutex<Vec<RenderWarning>>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> InterpreterSettings {
    let mut s = warning_settings(settings, warnings);
    if let Some(flag) = cancel {
        s.cancelled = Some(flag.clone());
    }
    s
}

fn record_stats(stats: &mut RenderStats, req: RenderRequest) {
    stats.render_requests += 1;
    if req.tile.is_some() {
        stats.tile_requests += 1;
    }
    match req.kind {
        RequestKind::Pixels => {
            stats.page_interpretations += 1;
            stats.rasterizations += 1;
        }
        RequestKind::Text => stats.text_interpretations += 1,
    }
}

fn warning_settings(settings: &InterpreterSettings, warnings: Arc<Mutex<Vec<RenderWarning>>>) -> InterpreterSettings {
    let target = warnings.clone();
    let extended_target = warnings;
    InterpreterSettings {
        warning_sink: Arc::new(move |warning| {
            // Nested forms, Type 3 glyphs and patterns are interpreted again and each reports the
            // exhausted budget: each warning is recorded once per page.
            let warning = match warning {
                InterpreterWarning::ContentTruncated => RenderWarning::ContentTruncated,
                InterpreterWarning::UnsupportedFont | InterpreterWarning::ImageDecodeFailure => return,
            };
            let mut warnings = lock(&target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        extended_warning_sink: Arc::new(move |warning| {
            // Colours that fell back, malformed indexed colour spaces, and Type 3 fonts without
            // `/Widths`: each warning is recorded once per page.
            let warning = match warning {
                ExtendedWarning::ColorFallback => RenderWarning::ColourFallback,
                ExtendedWarning::MalformedIndexedImage => RenderWarning::MalformedIndexedImage,
                ExtendedWarning::Type3WidthsMissing => RenderWarning::Type3WidthsMissing,
            };
            let mut warnings = lock(&extended_target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        ..settings.clone()
    }
}

fn take_warnings(warnings: &Mutex<Vec<RenderWarning>>) -> Vec<RenderWarning> {
    std::mem::take(&mut *lock(warnings))
}

/// A single-threaded renderer over one parsed document (used by the CLI and tests).
pub struct PageRenderer {
    config: RenderConfig,
    /// The parsed document, or what to tell the user when it could not be opened.
    pdf: Result<Arc<ParsedPdf>, String>,
    settings: InterpreterSettings,
    stats: RenderStats,
}

/// Stack-scoped warm rendering session bound to a single [`ParsedPdf`].
///
/// Holds separate `screen` and `output` [`VariantCaches`] so repeated page renders and text
/// extractions reuse decoded fonts, images, and ICC profiles without `unsafe`.
pub struct RenderSession<'a> {
    pdf: &'a Pdf,
    shared_cache: &'a SharedDecodeCache,
    config: &'a RenderConfig,
    settings: &'a InterpreterSettings,
    stats: &'a mut RenderStats,
    screen: VariantCaches<'a>,
    output: VariantCaches<'a>,
}

impl<'a> RenderSession<'a> {
    /// Render one page using the session's warm caches. Never panics.
    pub fn render(&mut self, req: RenderRequest, cancel: Option<&Arc<AtomicBool>>) -> RenderedPage {
        let start = Stopwatch::start();
        record_stats(self.stats, req);
        let caches = if uses_screen_cache(self.config, &req) { &mut self.screen } else { &mut self.output };
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let settings = request_settings(self.settings, warnings.clone(), cancel);
        let r = render_page(self.pdf, caches, &settings, self.config, req);
        if matches!(r, Err(RenderErr::Failed { panicked: true, .. })) {
            *caches = VariantCaches::with_shared(self.shared_cache.clone());
        }
        let warnings = take_warnings(&warnings);
        finish(req, start, r, warnings)
    }

    /// Extract one page for statistics, with semantic exclusions and warm text caches.
    /// Never rasterizes or panics.
    pub fn filtered_text(
        &mut self,
        page: usize,
        filter: crate::text::TextFilter,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<crate::PageText, crate::text::ExtractError> {
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(crate::text::ExtractError::Cancelled);
        }
        let caches = if self.config.system_fonts { &mut self.screen } else { &mut self.output };
        let mut settings = self.settings.clone();
        if let Some(flag) = cancel {
            settings.cancelled = Some(flag.clone());
        }
        match catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_with_cache(self.pdf, page, &caches.text, &settings, filter))) {
            Ok(result) => result,
            Err(panic) => {
                *caches = VariantCaches::with_shared(self.shared_cache.clone());
                Err(crate::text::ExtractError::Failed(format!("text extraction failed: {}", panic_message(&panic))))
            }
        }
    }
}

impl PageRenderer {
    pub fn new(bytes: Arc<Vec<u8>>, config: RenderConfig) -> Self {
        let pdf = ParsedPdf::open(bytes, config.password.as_deref()).map_err(open_error_message);
        let settings = config.settings();
        Self { config, pdf, settings, stats: RenderStats { parser_builds: 1, ..RenderStats::default() } }
    }

    /// Create a renderer directly from an already-parsed [`ParsedPdf`] without re-parsing.
    pub fn from_parsed(parsed: Arc<ParsedPdf>, config: RenderConfig) -> Self {
        let settings = config.settings();
        Self { config, pdf: Ok(parsed), settings, stats: RenderStats::default() }
    }

    pub fn page_count(&self) -> usize {
        self.pdf.as_ref().map_or(0, |p| p.page_count())
    }

    /// Snapshot the work counters collected by this renderer.
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Extract one page for statistics, with semantic exclusions. Never rasterizes or panics.
    pub fn filtered_text(&mut self, page: usize, filter: crate::text::TextFilter) -> Result<crate::PageText, String> {
        let pdf = self.pdf.as_ref().map_err(String::clone)?;
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_filtered(pdf.pdf(), page, &self.settings, filter)))
            .map_err(|e| format!("text extraction failed: {}", panic_message(&e)))?
    }

    /// Render one page. Never panics.
    pub fn render(&mut self, req: RenderRequest) -> RenderedPage {
        self.render_cancellable(req, None)
    }

    /// Render one page with optional cooperative cancellation. Never panics.
    pub fn render_cancellable(&mut self, req: RenderRequest, cancel: Option<&Arc<AtomicBool>>) -> RenderedPage {
        let start = Stopwatch::start();
        if self.pdf.is_ok() {
            record_stats(&mut self.stats, req);
        }
        let parsed = match self.pdf.as_ref() {
            Ok(parsed) => parsed,
            Err(e) => return finish(req, start, Err(RenderErr::Failed { message: e.clone(), panicked: false }), Vec::new()),
        };
        let caches = VariantCaches::with_shared(parsed.shared_cache().clone());
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let settings = request_settings(&self.settings, warnings.clone(), cancel);
        let r = render_page(parsed.pdf(), &caches, &settings, &self.config, req);
        let warnings = take_warnings(&warnings);
        finish(req, start, r, warnings)
    }

    /// Execute a batch of renders and text extractions sharing stack-scoped warm caches.
    pub fn with_session<R>(&mut self, f: impl FnOnce(&mut RenderSession<'_>) -> R) -> Result<R, String> {
        let parsed = self.pdf.as_ref().map_err(String::clone)?.clone();
        let pdf = parsed.pdf();
        let shared_cache = parsed.shared_cache();
        let mut session = RenderSession {
            pdf,
            shared_cache,
            config: &self.config,
            settings: &self.settings,
            stats: &mut self.stats,
            screen: VariantCaches::with_shared(shared_cache.clone()),
            output: VariantCaches::with_shared(shared_cache.clone()),
        };
        Ok(f(&mut session))
    }
}

fn open_error_message(error: crate::OpenError) -> String {
    match error {
        e @ (crate::OpenError::NeedsPassword | crate::OpenError::WrongPassword) => e.to_string(),
        crate::OpenError::Cancelled => "opening the document was cancelled".into(),
        _ => "the document could not be parsed".into(),
    }
}

fn parse(bytes: &Arc<Vec<u8>>, password: Option<&str>) -> Option<Pdf> {
    load(bytes, password).ok()
}

/// [`parse`], saying why a document did not open: a missing or incorrect password in the words
/// [`inspect`](crate::inspect) uses (ISO 32000-2 §7.6.4.1), anything else as a parse failure.
/// Never panics.
fn load(bytes: &Arc<Vec<u8>>, password: Option<&str>) -> Result<Pdf, String> {
    crate::backend::open(bytes.clone(), password).map_err(open_error_message)
}

pub(crate) fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

#[cfg(test)]
mod tests;
