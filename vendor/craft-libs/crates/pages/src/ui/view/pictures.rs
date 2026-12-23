//! The leaves of the page view: `PageMetrics`, which carries the view's spacing from the style, and `PagePictures`,
//! which paints the two-tier progressive LOD (1280 px preview fallback + sharp base page) and fixed `512×512`
//! high-zoom tile pyramid over the page frames.

use super::{PageSource, PlacedPage};
use crate::layout::PageSpacing;
use crate::ui::access::{AccessDescriber, describe};
use craft_behavior::{Input, Metrics, Sense};
use craft_theme::ComponentSet;
use craft_ui::contract::{Access, Common, Component, Cx, DisabledLook, MeasureCx, NoValue, Outcome, PaintUi, Role};
use craft_ui::primitives::textures::{
    Priority, Revision, StateLook, TextureBudget, TextureState, TextureStoreOptions, ThumbFit, ThumbPaint, ThumbRender, ThumbRequest, ThumbSource,
    ThumbnailOptions, Thumbnails, texture_side,
};
use craft_ui::style::{ComponentStyle, DataColor, StyleCx};
use egui::{Context, Id, Rect, Response, Vec2, pos2, vec2};
use std::sync::Arc;

/// Maximum longest side (in physical pixels) of a whole-page base texture before switching to
/// the fixed `512×512` tile pyramid for high-zoom detail.
pub(super) const BASE_MAX_SIDE: u32 = 2048;

/// Side length (in physical pixels) of one fixed tile in the high-zoom tile pyramid.
pub(super) const TILE_SIZE: u32 = 512;

/// Maximum longest side (in physical pixels) of a fast progressive LOD preview texture.
pub(super) const PREVIEW_MAX_SIDE: u32 = 1280;

/// How far from the viewport (in view heights) preview textures stay resident in `preview_store`.
pub(super) const PREVIEW_REACH: f32 = 2.0;

/// Maximum number of upcoming pages in the scroll direction prefetched into `preview_store`.
pub(super) const PREVIEW_PREFETCH_PAGES: usize = 6;

const MIB: usize = 1024 * 1024;

/// Cache key of one fixed `512×512` tile in the high-zoom tile pyramid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TileKey {
    pub(super) page: usize,
    pub(super) lod_side: u32,
    pub(super) tx: u16,
    pub(super) ty: u16,
}

/// Forwarding adapter exposing a [`PageSource`] (`ThumbSource<usize>`) to `Thumbnails<TileKey>`.
struct TileSource<'a>(&'a dyn PageSource);

impl ThumbSource<TileKey> for TileSource<'_> {
    fn revision_guard(&self, key: &TileKey, request: &ThumbRequest) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.0.revision_guard(&key.page, request)
    }

    fn revision(&self, key: &TileKey, request: &ThumbRequest) -> Revision {
        self.0.revision(&key.page, request)
    }

    fn render(&self, key: &TileKey, request: &ThumbRequest) -> ThumbRender {
        self.0.render(&key.page, request)
    }
}

/// Per-visible-page draw metadata computed once per pass in `run_pass` and handed to `PagePictures`.
pub(super) struct PageDrawMeta {
    /// Unsnapped physical pixel size `(w, h)` of the page at the current zoom (pan-invariant).
    pub(super) pixel_size: (u32, u32),
    /// Fast 1280 px preview state from `preview_store` for smooth GPU upscaling while sharp loads.
    pub(super) preview: TextureState,
}

/// The page view's three picture stores: sharp whole pages (capped at `BASE_MAX_SIDE`), fixed
/// `512×512` high-zoom tiles, and fast 1280 px progressive LOD previews.
pub(super) struct PageStores {
    pub(super) pages: Thumbnails<usize>,
    pub(super) tiles: Thumbnails<TileKey>,
    pub(super) previews: Thumbnails<usize>,
}

fn pages_options(ctx: &Context) -> ThumbnailOptions {
    let max_side = texture_side(ctx).min(BASE_MAX_SIDE);
    #[cfg(not(target_arch = "wasm32"))]
    let store = TextureStoreOptions::pages().budget(TextureBudget::new(64 * MIB, 16).uploads(24, 32 * MIB));
    #[cfg(target_arch = "wasm32")]
    let store = TextureStoreOptions::pages();
    ThumbnailOptions::new().max_side(max_side).store(store)
}

fn tiles_options(ctx: &Context) -> ThumbnailOptions {
    let max_side = texture_side(ctx).min(TILE_SIZE);
    #[cfg(not(target_arch = "wasm32"))]
    let store = TextureStoreOptions::pages().budget(TextureBudget::new(32 * MIB, 64).uploads(24, 32 * MIB));
    #[cfg(target_arch = "wasm32")]
    let store = TextureStoreOptions::pages().budget(TextureBudget::new(48 * MIB, 64));
    ThumbnailOptions::new().max_side(max_side).store(store)
}

fn previews_options(ctx: &Context) -> ThumbnailOptions {
    let max_side = texture_side(ctx).min(PREVIEW_MAX_SIDE);
    #[cfg(not(target_arch = "wasm32"))]
    let store = TextureStoreOptions::pages().budget(TextureBudget::new(32 * MIB, 32).uploads(24, 32 * MIB));
    #[cfg(target_arch = "wasm32")]
    let store = TextureStoreOptions::pages().budget(TextureBudget::new(16 * MIB, 128));
    ThumbnailOptions::new().max_side(max_side).store(store)
}

/// Returns the page view's three picture stores under `owner` (the page view's body id).
pub(super) fn page_stores(ctx: &Context, owner: Id) -> PageStores {
    PageStores {
        pages: Thumbnails::in_context(ctx, owner.with("pictures"), pages_options(ctx)),
        tiles: Thumbnails::in_context(ctx, owner.with("tiles"), tiles_options(ctx)),
        previews: Thumbnails::in_context(ctx, owner.with("previews"), previews_options(ctx)),
    }
}

/// Builds a 1280 px progressive preview request for a screen with scale `ppp`.
pub(super) fn preview_request(ppp: f32) -> ThumbRequest {
    let safe_ppp = if ppp.is_finite() && ppp > 0.0 { ppp } else { 1.0 };
    ThumbRequest::for_cell(PREVIEW_MAX_SIDE as f32 / safe_ppp, safe_ppp).preview(true)
}

/// Productivity inter-page gap as a multiple of `space.gap.section`: 18 pt in Compact (Word's gap) and 24 pt in
/// Comfortable.
const PRODUCTIVITY_GAP_RATIO: f32 = 1.5;

/// The style of the page view's spacing: the gap between pages, the margin, the side column, Hide White Space's pad
/// and its seam, from the tokens and the scope's [`ComponentSet`].
#[derive(Clone, Debug, PartialEq, ComponentStyle)]
#[non_exhaustive]
pub struct PageMetricsStyle {
    #[style(metrics)]
    metrics: Metrics,
    /// Between pages, and between rows.
    gap: f32,
    /// Above the first and below the last row.
    margin: f32,
    /// Kept clear at each side.
    side: f32,
    /// What Hide White Space leaves above and below a page's text area, at 100 % zoom.
    white_space_pad: f32,
    /// The seam Hide White Space draws between pages.
    seam: f32,
}

/// What the metrics report: the spacing the layout uses.
#[derive(Debug)]
pub(super) struct PageMetricsOutput {
    response: Response,
    pub(super) spacing: PageSpacing,
}

impl Outcome for PageMetricsOutput {
    type Value = NoValue;

    fn response(&self) -> &Response {
        &self.response
    }
}

/// A leaf of no size that gives the page view its spacing from the resolved style, so the layout never reads tokens.
#[derive(craft_ui::contract::Component)]
pub(super) struct PageMetrics {
    #[common]
    common: Common,
}

impl PageMetrics {
    pub(super) fn new() -> Self {
        PageMetrics { common: Common::new() }
    }
}

impl Component for PageMetrics {
    const ROLE: Role = Role::None;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const INPUT: Input = Input::Display;
    const SHOWS_LABEL: bool = false;
    const OVERLAYS: bool = false;
    type Style = PageMetricsStyle;
    type Output = PageMetricsOutput;

    fn style(cx: &StyleCx<'_>, _: PageMetricsStyleKey) -> PageMetricsStyle {
        let tokens = cx.tokens;
        match cx.set() {
            // With `PageInsets::Theme` (PdfCraft's page view) the creative set's spacing is the theme's page insets.
            ComponentSet::Creative if cx.env::<super::PageInsets>() == super::PageInsets::Theme => {
                let inset = tokens.space.inset;
                PageMetricsStyle {
                    metrics: Metrics::new(),
                    gap: inset.page_gap,
                    margin: inset.page_margin,
                    side: inset.page_side,
                    white_space_pad: tokens.space.gap.inline,
                    seam: tokens.stroke.thin,
                }
            }
            ComponentSet::Creative => PageMetricsStyle {
                metrics: Metrics::new(),
                gap: tokens.space.gap.section,
                margin: tokens.space.pad.roomy,
                side: tokens.size.rail.width,
                white_space_pad: tokens.space.gap.inline,
                seam: tokens.stroke.thin,
            },
            ComponentSet::Productivity => {
                let gap = tokens.space.gap.section * PRODUCTIVITY_GAP_RATIO;
                PageMetricsStyle {
                    metrics: Metrics::new(),
                    gap,
                    margin: gap,
                    side: gap,
                    white_space_pad: tokens.space.gap.stack,
                    seam: tokens.stroke.thin,
                }
            }
        }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> Vec2 {
        Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn finish(self, cx: Cx<'_, Self>) -> PageMetricsOutput {
        let style = &cx.style;
        let spacing = PageSpacing {
            gap: f64::from(style.gap),
            margin: f64::from(style.margin),
            side: f64::from(style.side),
            white_space_pad: f64::from(style.white_space_pad),
            seam: f64::from(style.seam),
        };
        PageMetricsOutput { response: cx.response.clone(), spacing }
    }
}

/// The style of the page pictures: they paint the pictures the source renders and nothing of their own.
#[derive(Clone, Debug, PartialEq, ComponentStyle)]
#[non_exhaustive]
pub struct PagePicturesStyle {
    #[style(metrics)]
    metrics: Metrics,
}

/// The pictures of the pages on screen, over their frames: each page's own picture, in the state the pass found it
/// (`PlacedPage::picture`, captioned while it renders or when it failed), and, for a page larger than the texture
/// side, a second picture of the part in view. Paint only; the describer adds the text under the pages to the
/// accessibility tree.
#[derive(craft_ui::contract::Component, craft_ui::contract::Props)]
#[component(canvas_control, content_painter)]
pub(super) struct PagePictures<'a> {
    #[common]
    common: Common,
    source: &'a dyn PageSource,
    pages: &'a [PlacedPage],
    meta: &'a [PageDrawMeta],
    /// The page view's body, whose picture stores these are (`page_stores`).
    owner: Id,
    /// The document's paper under each picture.
    paper: DataColor,
    /// Sharp renders of the high-zoom tile pyramid wait while the view zooms, resizes or pans.
    #[prop]
    hold_detail: bool,
    /// Pages meet with no gap between them: a picture must reach its placed far edge so no paper strip shows at the seam.
    #[prop]
    gapless: bool,
    /// The description of the text under the pages.
    #[prop]
    describer: Option<&'a dyn AccessDescriber>,
}

impl<'a> PagePictures<'a> {
    pub(super) fn new(source: &'a dyn PageSource, pages: &'a [PlacedPage], owner: Id, paper: DataColor) -> Self {
        PagePictures { common: Common::new(), source, pages, meta: &[], owner, paper, hold_detail: false, gapless: false, describer: None }
    }

    pub(super) fn meta(mut self, meta: &'a [PageDrawMeta]) -> Self {
        self.meta = meta;
        self
    }

    fn paint_page(
        &self,
        painter: &mut craft_ui::primitives::ContentPainterCx<'_>,
        stores: &PageStores,
        placed: &PlacedPage,
        meta: Option<&PageDrawMeta>,
        band: Rect,
    ) {
        let ppp = painter.pixels_per_point();
        let paint = ThumbPaint::default().paper(self.paper).states(StateLook::Captioned);
        // Painting precedence:
        // 1. Sharp page (or its cached stand-in while a higher resolution renders),
        // 2. Cached 1280 px preview GPU-upscaled smoothly (zero blank "Rendering..." flash),
        // 3. Crisp paper placeholder (or failure/loading caption when nothing is cached yet).
        if placed.picture.shown().is_none()
            && !matches!(placed.picture, TextureState::Failed { .. } | TextureState::Empty)
            && let Some(preview) = meta.map(|m| &m.preview).filter(|p| p.shown().is_some())
        {
            let fit = if self.gapless { ThumbFit::Cover } else { ThumbFit::Contain };
            stores.previews.paint(painter, placed.rect, preview, &ThumbPaint::default().paper(self.paper).fit(fit));
        } else {
            let (target, fit) = texel_aligned(placed.rect, &placed.picture, ppp, self.gapless);
            stores.pages.paint(painter, target, &placed.picture, &paint.fit(fit));
        }

        let ctx = painter.painter.ctx().clone();
        let device_side = texture_side(&ctx);
        let pixel_size = meta.map_or_else(
            || ((placed.rect.width() * ppp).round().max(1.0) as u32, (placed.rect.height() * ppp).round().max(1.0) as u32),
            |m| m.pixel_size,
        );
        if let Some(grid) = TileGrid::of(placed.page, placed.rect, band, pixel_size, device_side, ppp) {
            self.paint_tiles(painter, stores, placed.rect, &grid);
        }
    }

    fn paint_tiles(&self, painter: &mut craft_ui::primitives::ContentPainterCx<'_>, stores: &PageStores, page_rect: Rect, grid: &TileGrid) {
        let ctx = painter.painter.ctx().clone();
        let ppp = painter.pixels_per_point();
        let tile_source = TileSource(self.source);
        let tile_paint = ThumbPaint::default().checker(false);

        for ty in grid.ty0..grid.ty1 {
            for tx in grid.tx0..grid.tx1 {
                let Some(spec) = grid.tile_spec(page_rect, tx, ty, ppp) else { continue };
                let state = stores.tiles.state(&ctx, &tile_source, &spec.key, &spec.request, Priority::VISIBLE);
                if matches!(state, TextureState::Ready(_)) {
                    let (target, fit) = tile_aligned(spec.rect, &state, ppp);
                    stores.tiles.paint(painter, target, &state, &tile_paint.fit(fit));
                }
            }
        }

        if !self.hold_detail {
            prefetch_perimeter_tiles(&ctx, &tile_source, stores, page_rect, grid, ppp);
        }
    }
}

fn prefetch_perimeter_tiles(ctx: &Context, tile_source: &TileSource<'_>, stores: &PageStores, page_rect: Rect, grid: &TileGrid, ppp: f32) {
    // Prefetch the 1-tile perimeter ring around the visible tiles at `Priority::NEAR`.
    for ty in grid.near_ty0..grid.near_ty1 {
        for tx in grid.near_tx0..grid.near_tx1 {
            if (grid.tx0..grid.tx1).contains(&tx) && (grid.ty0..grid.ty1).contains(&ty) {
                continue;
            }
            if let Some(spec) = grid.tile_spec(page_rect, tx, ty, ppp) {
                let _ = stores.tiles.state(ctx, tile_source, &spec.key, &spec.request, Priority::NEAR);
            }
        }
    }
}

impl Component for PagePictures<'_> {
    const ROLE: Role = Role::GROUP;
    const DISABLED: DisabledLook = DisabledLook::Faded;
    const ALT_ROLES: &'static [Role] = &[Role::None];
    const PARTS: bool = false;
    const STOPS: bool = false;
    const INPUT: Input = Input::Display;
    const SHOWS_LABEL: bool = false;
    const OVERLAYS: bool = false;
    type Style = PagePicturesStyle;
    type Output = Response;

    fn style(_: &StyleCx<'_>, _: PagePicturesStyleKey) -> PagePicturesStyle {
        PagePicturesStyle { metrics: Metrics::new() }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> Vec2 {
        Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, cx: &Cx<'_, Self>) {
        let mut painter = ui.content_painter(cx);
        let ctx = painter.painter.ctx().clone();
        let base = painter.painter.clone();
        let inside = base.clip_rect();
        let stores = page_stores(&ctx, self.owner);
        stores.tiles.hold(self.hold_detail);
        for (index, placed) in self.pages.iter().enumerate() {
            let (top, bottom) = placed.band;
            let band = Rect::from_min_max(pos2(placed.rect.min.x, placed.rect.min.y + top), pos2(placed.rect.max.x, placed.rect.min.y + bottom))
                .intersect(inside);
            painter.painter = base.with_clip_rect(band);
            self.paint_page(&mut painter, &stores, placed, self.meta.get(index), band);
        }
    }

    fn access(&self, access: &mut Access, _: &Cx<'_, Self>) {
        // The text nodes hang under this component's node; without a describer it stands for none.
        match self.describer {
            Some(describer) => describe(access, self.pages, describer),
            None => {
                access.role(Role::None);
            }
        }
    }

    fn finish(self, cx: Cx<'_, Self>) -> Response {
        cx.response.clone()
    }
}

/// Rendered sizes a picture may differ from its place by, in pixels, and still be shown texel for texel: the side is
/// rounded to whole pixels and the renderer rounds the other side again.
const TEXEL_SLACK: f32 = 2.0;

/// Where a ready `picture` of `rect` shows texel for texel, and how it fits: from `rect`'s corner on the pixel grid,
/// at the picture's own size, when that is within [`TEXEL_SLACK`] of `rect` in pixels. Scaled by even a pixel, the
/// picture would be resampled and every line and glyph blurred (storytold/pdfcraft#8820). A stand-in at another zoom
/// and a picture lowered past the texture side are fitted into `rect` as before (`ThumbFit::Contain`). When
/// `cover_edges` is set for gapless pages and the picture stops short of `rect`'s rounded far edge, `ThumbFit::Cover`
/// fills `rect` so neighboring pages stay flush without a 1-pixel paper strip (`Contain` would still letterbox it).
fn texel_aligned(rect: Rect, picture: &TextureState, ppp: f32, cover_edges: bool) -> (Rect, ThumbFit) {
    let TextureState::Ready(texture) = picture else { return (rect, ThumbFit::Contain) };
    let texels = texture.size_vec2();
    if !ppp.is_finite() || ppp <= 0.0 || (texels - rect.size() * ppp).abs().max_elem() >= TEXEL_SLACK {
        return (rect, ThumbFit::Contain);
    }
    let min_px = vec2((rect.min.x * ppp).round(), (rect.min.y * ppp).round());
    if cover_edges {
        let max_px = vec2((rect.max.x * ppp).round(), (rect.max.y * ppp).round());
        if min_px.x + texels.x < max_px.x || min_px.y + texels.y < max_px.y {
            return (rect, ThumbFit::Cover);
        }
    }
    (Rect::from_min_max(pos2(min_px.x / ppp, min_px.y / ppp), pos2((min_px.x + texels.x) / ppp, (min_px.y + texels.y) / ppp)), ThumbFit::Contain)
}

/// Alignment helper for fixed `512×512` tiles: keeps 1:1 texel mapping when exact and falls back
/// to `ThumbFit::Cover` so neighboring tiles always meet seamlessly on shared physical pixel edges.
fn tile_aligned(rect: Rect, picture: &TextureState, ppp: f32) -> (Rect, ThumbFit) {
    let TextureState::Ready(texture) = picture else { return (rect, ThumbFit::Cover) };
    let texels = texture.size_vec2();
    if !ppp.is_finite() || ppp <= 0.0 || (texels - rect.size() * ppp).abs().max_elem() >= TEXEL_SLACK {
        return (rect, ThumbFit::Cover);
    }
    let min_px = vec2((rect.min.x * ppp).round(), (rect.min.y * ppp).round());
    let max_px = vec2((rect.max.x * ppp).round(), (rect.max.y * ppp).round());
    if min_px.x + texels.x < max_px.x || min_px.y + texels.y < max_px.y {
        return (rect, ThumbFit::Cover);
    }
    (Rect::from_min_max(pos2(min_px.x / ppp, min_px.y / ppp), pos2((min_px.x + texels.x) / ppp, (min_px.y + texels.y) / ppp)), ThumbFit::Contain)
}

/// One tile's cache key, render request and exact screen rectangle.
struct TileSpec {
    key: TileKey,
    request: ThumbRequest,
    rect: Rect,
}

/// Fixed `512×512` tile grid for a page whose longest physical side exceeds `BASE_MAX_SIDE`.
#[derive(Clone, Copy, Debug)]
pub(super) struct TileGrid {
    page: usize,
    px_w: u32,
    px_h: u32,
    lod_side: u32,
    step_x: u32,
    step_y: u32,
    tx0: u32,
    tx1: u32,
    ty0: u32,
    ty1: u32,
    near_tx0: u32,
    near_tx1: u32,
    near_ty0: u32,
    near_ty1: u32,
    keep_tx0: u32,
    keep_tx1: u32,
    keep_ty0: u32,
    keep_ty1: u32,
}

impl TileGrid {
    /// Computes the visible, 1-tile prefetch perimeter and 2-tile retention bounds for `page_index`
    /// at physical size `pixel_size`, or `None` when the base page texture is already as fine as the screen.
    pub(super) fn of(
        page_index: usize,
        page_rect: Rect,
        shown: Rect,
        pixel_size: (u32, u32),
        device_side: u32,
        ppp: f32,
    ) -> Option<TileGrid> {
        let seen = page_rect.intersect(shown);
        if !(seen.width() > 0.0 && seen.height() > 0.0 && page_rect.width() > 0.0 && page_rect.height() > 0.0 && ppp.is_finite() && ppp > 0.0) {
            return None;
        }
        let (px_w, px_h) = (pixel_size.0.max(1), pixel_size.1.max(1));
        let lod_side = px_w.max(px_h);
        if lod_side <= device_side.min(BASE_MAX_SIDE) {
            return None;
        }
        let tile_px = TILE_SIZE.min(device_side).max(16);
        let max_tiles = u32::from(u16::MAX);
        let step_x = tile_px.max(px_w.div_ceil(max_tiles));
        let step_y = tile_px.max(px_h.div_ceil(max_tiles));
        let cols = px_w.div_ceil(step_x).max(1);
        let rows = px_h.div_ceil(step_y).max(1);

        let u0 = ((seen.min.x - page_rect.min.x) / page_rect.width()).clamp(0.0, 1.0);
        let u1 = ((seen.max.x - page_rect.min.x) / page_rect.width()).clamp(u0, 1.0);
        let v0 = ((seen.min.y - page_rect.min.y) / page_rect.height()).clamp(0.0, 1.0);
        let v1 = ((seen.max.y - page_rect.min.y) / page_rect.height()).clamp(v0, 1.0);

        let sx0 = (u0 * px_w as f32).floor().clamp(0.0, (px_w - 1) as f32) as u32;
        let sx1 = (u1 * px_w as f32).ceil().clamp(1.0, px_w as f32) as u32;
        let sy0 = (v0 * px_h as f32).floor().clamp(0.0, (px_h - 1) as f32) as u32;
        let sy1 = (v1 * px_h as f32).ceil().clamp(1.0, px_h as f32) as u32;

        let tx0 = (sx0 / step_x).min(cols - 1);
        let tx1 = sx1.div_ceil(step_x).clamp(tx0 + 1, cols);
        let ty0 = (sy0 / step_y).min(rows - 1);
        let ty1 = sy1.div_ceil(step_y).clamp(ty0 + 1, rows);

        Some(TileGrid {
            page: page_index,
            px_w,
            px_h,
            lod_side,
            step_x,
            step_y,
            tx0,
            tx1,
            ty0,
            ty1,
            near_tx0: tx0.saturating_sub(1),
            near_tx1: (tx1 + 1).min(cols),
            near_ty0: ty0.saturating_sub(1),
            near_ty1: (ty1 + 1).min(rows),
            keep_tx0: tx0.saturating_sub(2),
            keep_tx1: (tx1 + 2).min(cols),
            keep_ty0: ty0.saturating_sub(2),
            keep_ty1: (ty1 + 2).min(rows),
        })
    }

    /// Whether `key` falls inside this page's active tile retention window at the current LOD.
    pub(super) fn keeps(&self, key: &TileKey) -> bool {
        key.page == self.page
            && key.lod_side == self.lod_side
            && (self.keep_tx0..self.keep_tx1).contains(&u32::from(key.tx))
            && (self.keep_ty0..self.keep_ty1).contains(&u32::from(key.ty))
    }

    fn tile_spec(&self, page_rect: Rect, tx: u32, ty: u32, ppp: f32) -> Option<TileSpec> {
        let x0 = tx.saturating_mul(self.step_x);
        let y0 = ty.saturating_mul(self.step_y);
        if x0 >= self.px_w || y0 >= self.px_h {
            return None;
        }
        let x1 = x0.saturating_add(self.step_x).min(self.px_w);
        let y1 = y0.saturating_add(self.step_y).min(self.px_h);
        let tx_u16 = u16::try_from(tx).ok()?;
        let ty_u16 = u16::try_from(ty).ok()?;
        let (w, h) = (self.px_w as f32, self.px_h as f32);
        let uv = Rect::from_min_max(pos2(x0 as f32 / w, y0 as f32 / h), pos2(x1 as f32 / w, y1 as f32 / h));
        let tile_side = (x1 - x0).max(y1 - y0).max(1).min(TILE_SIZE);
        let request = ThumbRequest::exact(tile_side as f32 / ppp, ppp).region(uv);
        let at = |f: egui::Pos2| pos2(page_rect.min.x + f.x * page_rect.width(), page_rect.min.y + f.y * page_rect.height());
        let rect = Rect::from_min_max(at(uv.min), at(uv.max));
        Some(TileSpec { key: TileKey { page: self.page, lod_side: self.lod_side, tx: tx_u16, ty: ty_u16 }, request, rect })
    }
}
