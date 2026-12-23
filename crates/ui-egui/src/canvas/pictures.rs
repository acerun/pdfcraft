//! The document's pages as pictures: what the page view, the Pages panel, Organize and the print preview ask the
//! framework's texture contract for. Revisions say when a picture is out of date; render jobs own what they read.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use craft::behavior::kurbo::Size;
use craft::host::queue::Cancel;
use craft::pages::ui::{PageRevision, PageSource};
use craft::ui::primitives::textures::{LoadFailure, LoadedPicture, Priority, Revision, ThumbRender, ThumbRequest, ThumbSource};
use egui::ColorImage;
use pdfcraft_engine::{DocId, Document, Session};
use pdfcraft_render::{
    DocInfo, PRINT_TAG, ParsedPdfHandle, Pixels, RenderCancel, RenderConfig, RenderPriority, RenderRequest, RenderRuntime, RenderStatus,
    RenderWarning, RequestKind, Tile,
};

use super::cache::{grayscale, texture_image};

/// Bridges a host queue cancellation token to the renderer's cooperative cancellation handle.
pub(crate) fn render_cancel(cancel: &Cancel) -> RenderCancel {
    RenderCancel::from_atomic(cancel.flag_arc())
}

/// A print preview picture: the page, in colour or as the monochrome print will be.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct PrintPage {
    /// The page, 0-based.
    pub page: usize,
    /// Converted to luminance, as Print ▸ Print in grayscale prints it.
    pub grayscale: bool,
}

/// Which generation of each page's picture is current: separate base-layer and comment-layer
/// counters (whole-document and per-page). Comment-only bumps advance `comment_of` and `of`
/// while leaving `base_of` untouched so the cached base raster stays hot.
#[derive(Clone, Debug, Default)]
pub struct PageRevisions {
    base: u64,
    bumps: HashMap<usize, u64>,
    comment_base: u64,
    comment_bumps: HashMap<usize, u64>,
}

impl PageRevisions {
    /// Every page's base and comment pictures are out of date.
    pub fn bump_all(&mut self) {
        self.base = self.base.wrapping_add(1);
        self.comment_base = self.comment_base.wrapping_add(1);
    }

    /// Only `page`'s base and comment pictures are out of date.
    pub fn bump(&mut self, page: usize) {
        let n = self.bumps.entry(page).or_insert(0);
        *n = n.wrapping_add(1);
        self.bump_comment(page);
    }

    /// Only `page`'s comment overlay is out of date; its base raster stays valid.
    pub fn bump_comment(&mut self, page: usize) {
        let n = self.comment_bumps.entry(page).or_insert(0);
        *n = n.wrapping_add(1);
    }

    /// Every page's comment overlay is out of date (e.g. View ▸ Hide all comments); base rasters
    /// stay valid.
    pub fn bump_all_comments(&mut self) {
        self.comment_base = self.comment_base.wrapping_add(1);
    }

    /// The combined generation of `page`'s picture: the document's and the page's own.
    pub fn of(&self, page: usize) -> (u64, u64) {
        let (bd, bp) = self.base_of(page);
        let (cd, cp) = self.comment_of(page);
        (bd.wrapping_add(cd), bp.wrapping_add(cp))
    }

    /// The base-layer generation of `page`: document-wide and per-page.
    pub fn base_of(&self, page: usize) -> (u64, u64) {
        (self.base, self.bumps.get(&page).copied().unwrap_or(0))
    }

    /// The comment-layer generation of `page`: document-wide and per-page.
    pub fn comment_of(&self, page: usize) -> (u64, u64) {
        (self.comment_base, self.comment_bumps.get(&page).copied().unwrap_or(0))
    }
}

/// Maximum number of base rasters kept in a view's [`BaseRasterCache`].
const BASE_RASTER_MAX_ENTRIES: usize = 2;
/// Maximum total RGBA bytes kept in a view's [`BaseRasterCache`] (16 MiB).
const BASE_RASTER_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct BaseRasterKey {
    doc_id: DocId,
    page: usize,
    base_rev: (u64, u64),
    side: u32,
    region_bits: Option<[u32; 4]>,
    rotation: u16,
    preview: bool,
    layers_hash: u64,
}

struct BaseRasterEntry {
    width: u32,
    height: u32,
    rgba: Arc<Pixels>,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct BaseRasterLru {
    entries: HashMap<BaseRasterKey, BaseRasterEntry>,
    total_bytes: usize,
    clock: u64,
}

/// Bounded LRU cache of comment-free base page rasters (`hide_comments: true`) shared with
/// background render jobs so comment edits re-composite over cached pixels without re-rasterizing
/// the page.
#[derive(Clone, Default)]
pub struct BaseRasterCache(Arc<Mutex<BaseRasterLru>>);

impl BaseRasterCache {
    fn lock(&self) -> MutexGuard<'_, BaseRasterLru> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, key: &BaseRasterKey) -> Option<(u32, u32, Arc<Pixels>)> {
        let mut lru = self.lock();
        lru.clock = lru.clock.wrapping_add(1);
        let tick = lru.clock;
        let entry = lru.entries.get_mut(key)?;
        entry.last_used = tick;
        Some((entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    fn insert(&self, key: BaseRasterKey, width: u32, height: u32, rgba: Arc<Pixels>) {
        let bytes = rgba.len();
        if bytes > BASE_RASTER_MAX_BYTES {
            return;
        }
        let mut lru = self.lock();
        if let Some(prev) = lru.entries.remove(&key) {
            lru.total_bytes = lru.total_bytes.saturating_sub(prev.bytes);
        }
        while lru.entries.len() >= BASE_RASTER_MAX_ENTRIES || lru.total_bytes.saturating_add(bytes) > BASE_RASTER_MAX_BYTES {
            let Some(oldest) = lru.entries.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| *k) else {
                break;
            };
            if let Some(evicted) = lru.entries.remove(&oldest) {
                lru.total_bytes = lru.total_bytes.saturating_sub(evicted.bytes);
            }
        }
        lru.clock = lru.clock.wrapping_add(1);
        let tick = lru.clock;
        lru.total_bytes = lru.total_bytes.saturating_add(bytes);
        lru.entries.insert(key, BaseRasterEntry { width, height, rgba, bytes, last_used: tick });
    }

    /// Drops every cached base raster (whole-document base invalidation).
    pub(crate) fn clear(&self) {
        let mut lru = self.lock();
        lru.entries.clear();
        lru.total_bytes = 0;
    }

    /// Drops cached base rasters belonging to `page`.
    pub(crate) fn forget_page(&self, page: usize) {
        let mut lru = self.lock();
        let BaseRasterLru { entries, total_bytes, .. } = &mut *lru;
        entries.retain(|k, e| {
            if k.page == page {
                *total_bytes = total_bytes.saturating_sub(e.bytes);
                false
            } else {
                true
            }
        });
    }
}

#[derive(Default)]
struct Reports {
    errors: HashMap<usize, String>,
    cut: BTreeSet<usize>,
    /// Pages with a render warning other than content truncation (#4340), by kind: the picture
    /// may be missing a colour or an image, or a Type 3 font's spacing may be approximate.
    warned: BTreeMap<usize, Vec<RenderWarning>>,
}

/// What render jobs found out about pages: why a page could not be drawn, and which pages were cut at the
/// renderer's limits. Shared with the jobs, which run on other threads.
#[derive(Clone, Default)]
pub struct RenderReports(Arc<Mutex<Reports>>);

impl RenderReports {
    fn lock(&self) -> MutexGuard<'_, Reports> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that `page` could not be rendered.
    pub fn error(&self, page: usize, message: String) {
        self.lock().errors.insert(page, message);
    }

    /// Records that `page`'s content was cut at the renderer's limits.
    pub fn cut(&self, page: usize) {
        self.lock().cut.insert(page);
    }

    /// Records a render warning other than content truncation for `page` (#4340), once per kind.
    pub fn warn(&self, page: usize, warning: RenderWarning) {
        let mut reports = self.lock();
        let listed = reports.warned.entry(page).or_default();
        if !listed.contains(&warning) {
            listed.push(warning);
        }
    }

    /// Forgets everything known about `page`: its content changed.
    pub fn forget(&self, page: usize) {
        let mut reports = self.lock();
        reports.errors.remove(&page);
        reports.cut.remove(&page);
        reports.warned.remove(&page);
    }

    /// Forgets every page's reports.
    pub fn clear(&self) {
        let mut reports = self.lock();
        reports.errors.clear();
        reports.cut.clear();
        reports.warned.clear();
    }

    /// The pages that could not be rendered with the reason, in page order.
    pub fn errors(&self) -> Vec<(usize, String)> {
        let mut all: Vec<(usize, String)> = self.lock().errors.iter().map(|(p, e)| (*p, e.clone())).collect();
        all.sort_unstable_by_key(|(p, _)| *p);
        all
    }

    /// The pages cut at the renderer's limits, in page order.
    pub fn cut_pages(&self) -> Vec<usize> {
        self.lock().cut.iter().copied().collect()
    }

    /// The pages with a render warning other than content truncation (#4340), each with its
    /// kinds, in page order.
    pub fn warned_pages(&self) -> Vec<(usize, Vec<RenderWarning>)> {
        self.lock().warned.iter().map(|(page, kinds)| (*page, kinds.clone())).collect()
    }
}

/// One document's pages as a [`PageSource`] and the source of print previews. It owns what a render job reads, so
/// jobs outlive the pass that made them.
pub struct DocPages<'a> {
    id: DocId,
    generation: u64,
    content_generation: u64,
    reload_generation: u64,
    sizes_stamp: u64,
    info: Option<&'a DocInfo>,
    document_ref: Option<&'a Document>,
    base_parsed: Option<ParsedPdfHandle>,
    layered: bool,
    base_cache: Option<BaseRasterCache>,
    runtime: Arc<RenderRuntime>,
    config: RenderConfig,
    rotation: u16,
    preview: bool,
    revisions: Option<&'a PageRevisions>,
    reports: Option<RenderReports>,
}

fn compute_sizes_stamp(id: DocId, content_generation: u64, reload_generation: u64, page_count: usize, rotation: u16) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    content_generation.hash(&mut hasher);
    reload_generation.hash(&mut hasher);
    page_count.hash(&mut hasher);
    rotation.hash(&mut hasher);
    hasher.finish()
}

impl<'a> DocPages<'a> {
    /// The pages of document `doc`; with no such document there are no pages.
    pub fn new(session: &'a Session, doc: DocId) -> Self {
        let document = session.get(doc);
        let content_generation = document.map_or(0, Document::content_generation);
        let reload_generation = document.map_or(0, Document::reload_generation);
        let page_count = document.map_or(0, |d| d.info.pages.len());
        let sizes_stamp = compute_sizes_stamp(doc, content_generation, reload_generation, page_count, 0);
        Self {
            id: doc,
            generation: document.map_or(0, |doc| doc.edit_generation()),
            content_generation,
            reload_generation,
            sizes_stamp,
            info: document.map(|d| &d.info),
            document_ref: document,
            base_parsed: document.map(|d| d.base_parsed().clone()),
            layered: document.is_some_and(Document::uses_layered_comments),
            base_cache: None,
            runtime: session.render_runtime(),
            config: session.render_config(doc).unwrap_or_default(),
            rotation: 0,
            preview: false,
            revisions: None,
            reports: None,
        }
    }

    /// Shows the pages turned by the view's rotation (degrees clockwise).
    #[must_use]
    pub fn rotated(mut self, degrees: u16) -> Self {
        self.rotation = degrees % 360;
        self.sizes_stamp = compute_sizes_stamp(self.id, self.content_generation, self.reload_generation, self.page_count(), self.rotation);
        self
    }

    /// Draws low-detail previews (thumbnails, Organize grid), skipping tiny images.
    #[must_use]
    pub fn preview(mut self, preview: bool) -> Self {
        self.preview = preview;
        self
    }

    /// Versions the pictures by `revisions`.
    #[must_use]
    pub fn revisions(mut self, revisions: &'a PageRevisions) -> Self {
        self.revisions = Some(revisions);
        self
    }

    /// Has render jobs report failures and cut pages to `reports`.
    #[must_use]
    pub fn reports(mut self, reports: &RenderReports) -> Self {
        self.reports = Some(reports.clone());
        self
    }

    /// Shares the view's bounded LRU of comment-free base page rasters for layered comment
    /// compositing.
    #[must_use]
    pub fn base_cache(mut self, cache: &BaseRasterCache) -> Self {
        self.base_cache = Some(cache.clone());
        self
    }

    fn effective_preview(&self, request: &ThumbRequest, print: Option<bool>) -> bool {
        print.is_none() && (self.preview || request.preview)
    }

    fn revision_of(&self, page: usize, request: &ThumbRequest, print: Option<bool>) -> Revision {
        let (base_gen, comment_gen) = self.revisions.map_or(((self.generation, 0), (self.generation, 0)), |r| (r.base_of(page), r.comment_of(page)));
        let region = request.region.map(|r| [r.min.x.to_bits(), r.min.y.to_bits(), r.max.x.to_bits(), r.max.y.to_bits()]);
        let effective_preview = self.effective_preview(request, print);
        Revision::of(&(
            self.id,
            base_gen,
            comment_gen,
            self.config.hide_comments,
            self.config.hide_watermarks,
            request.side,
            region,
            self.rotation,
            print,
            effective_preview,
        ))
    }

    fn page_render_spec(&self, page: usize, request: &ThumbRequest, print: Option<bool>) -> Result<PageRenderSpec, LoadFailure> {
        let Some(info) = self.info.and_then(|i| i.pages.get(page)) else {
            return Err(LoadFailure::Missing);
        };
        // The renderer applies `extra_rotation` before scaling and tile translation, so `request.region`
        // (already in the rotated view frame) maps directly onto the rotated page dimensions.
        let (pw, ph) =
            if self.rotation % 180 == 90 { (f64::from(info.height), f64::from(info.width)) } else { (f64::from(info.width), f64::from(info.height)) };
        let region = request.region;
        let part = region.map_or((pw, ph), |r| (f64::from(r.width()) * pw, f64::from(r.height()) * ph));
        let scale = (f64::from(request.side) / part.0.max(part.1).max(1e-3)) as f32;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(LoadFailure::Unreadable);
        }
        let tile = region.map(|r| Tile {
            x: (f64::from(r.min.x) * pw * f64::from(scale)).floor().max(0.0) as u32,
            y: (f64::from(r.min.y) * ph * f64::from(scale)).floor().max(0.0) as u32,
            w: (part.0 * f64::from(scale)).ceil().max(1.0) as u32,
            h: (part.1 * f64::from(scale)).ceil().max(1.0) as u32,
        });
        let effective_preview = self.effective_preview(request, print);
        let priority = if print.is_some() || self.preview {
            RenderPriority::Thumbnail
        } else if request.priority >= Priority::VISIBLE {
            if tile.is_some() {
                RenderPriority::Tile
            } else if effective_preview {
                RenderPriority::VisiblePreview
            } else {
                RenderPriority::Visible
            }
        } else if effective_preview {
            RenderPriority::Thumbnail
        } else {
            RenderPriority::Prefetch
        };
        let region_bits = region.map(|r| [r.min.x.to_bits(), r.min.y.to_bits(), r.max.x.to_bits(), r.max.y.to_bits()]);
        Ok(PageRenderSpec { page, scale, tile, effective_preview, priority, rotation: self.rotation, region_bits })
    }

    /// The job making `page` at `request`; `print` is `Some(grayscale)` for a print preview.
    fn render_page(&self, page: usize, request: &ThumbRequest, print: Option<bool>) -> ThumbRender {
        let spec = match self.page_render_spec(page, request, print) {
            Ok(spec) => spec,
            Err(err) => return ThumbRender::Later(Box::new(move |_| Err(err))),
        };
        if self.layered
            && print.is_none()
            && let Some(base_parsed) = self.base_parsed.clone()
        {
            let comment_layer = if self.config.hide_comments { None } else { self.document_ref.and_then(|d| d.page_comment_layer(page)) };
            if !comment_layer.as_ref().is_some_and(|l| l.needs_full_fallback) {
                let passes: Vec<(bool, Arc<Vec<u8>>)> =
                    comment_layer.map(|l| l.passes.iter().map(|p| (p.multiply, Arc::clone(&p.pdf))).collect()).unwrap_or_default();
                let base_key = BaseRasterKey {
                    doc_id: self.id,
                    page,
                    base_rev: self.revisions.map_or((self.generation, 0), |r| r.base_of(page)),
                    side: request.side,
                    region_bits: spec.region_bits,
                    rotation: spec.rotation,
                    preview: spec.effective_preview,
                    layers_hash: hash_base_config(&self.config),
                };
                let job = LayeredRenderJob {
                    spec,
                    base_parsed,
                    base_cache: self.base_cache.clone(),
                    base_key,
                    passes,
                    runtime: self.runtime.clone(),
                    config: self.config.clone().on_screen(),
                    reports: self.reports.clone(),
                };
                return ThumbRender::Later(Box::new(move |cancel| job.run(cancel)));
            }
        }
        let Some(parsed) = self.document_ref.map(Document::parsed) else {
            return ThumbRender::Later(Box::new(|_| Err(LoadFailure::Missing)));
        };
        let job = SinglePassRenderJob {
            spec,
            parsed,
            runtime: self.runtime.clone(),
            // Installed faces draw on screen only: a print preview must match the printout.
            config: if print.is_some() { self.config.clone() } else { self.config.clone().on_screen() },
            print,
            reports: self.reports.clone(),
        };
        ThumbRender::Later(Box::new(move |cancel| job.run(cancel)))
    }
}

struct PageRenderSpec {
    page: usize,
    scale: f32,
    tile: Option<Tile>,
    effective_preview: bool,
    priority: RenderPriority,
    rotation: u16,
    region_bits: Option<[u32; 4]>,
}

struct SinglePassRenderJob {
    spec: PageRenderSpec,
    parsed: ParsedPdfHandle,
    runtime: Arc<RenderRuntime>,
    config: RenderConfig,
    print: Option<bool>,
    reports: Option<RenderReports>,
}

impl SinglePassRenderJob {
    fn run(self, cancel: &Cancel) -> Result<LoadedPicture, LoadFailure> {
        if cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        let tag = if self.print.is_some() { PRINT_TAG } else { 0 };
        let req = RenderRequest {
            page: self.spec.page,
            kind: RequestKind::Pixels,
            tile: self.spec.tile,
            scale: self.spec.scale,
            tag,
            preview: self.spec.effective_preview,
            extra_rotation: self.spec.rotation,
        };
        let out = self.runtime.render_blocking(&self.parsed, self.config, req, self.spec.priority, render_cancel(cancel));
        if out.status == RenderStatus::Cancelled || cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        if let Some(reports) = &self.reports {
            record_warnings(reports, self.spec.page, self.spec.tile.is_none(), &out.warnings);
        }
        if let Some(error) = out.error {
            log::warn!("page {}: {error}", self.spec.page + 1);
            if let Some(reports) = &self.reports {
                reports.error(self.spec.page, error.clone());
            }
            return Err(LoadFailure::Message(error));
        }
        let size = [out.width as usize, out.height as usize];
        if size[0] == 0 || size[1] == 0 {
            return Err(LoadFailure::Unreadable);
        }
        let image = texture_image(size, out.rgba);
        Ok(LoadedPicture::Image(if self.print == Some(true) { grayscale(image) } else { image }))
    }
}

struct LayeredRenderJob {
    spec: PageRenderSpec,
    base_parsed: ParsedPdfHandle,
    base_cache: Option<BaseRasterCache>,
    base_key: BaseRasterKey,
    passes: Vec<(bool, Arc<Vec<u8>>)>,
    runtime: Arc<RenderRuntime>,
    config: RenderConfig,
    reports: Option<RenderReports>,
}

impl LayeredRenderJob {
    fn run(self, cancel: &Cancel) -> Result<LoadedPicture, LoadFailure> {
        if cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        let cache_eligible = !self.passes.is_empty() && !self.spec.effective_preview && self.spec.tile.is_none();
        if !cache_eligible {
            if self.passes.is_empty()
                && let Some((width, height, base_rgba)) = self.base_cache.as_ref().and_then(|c| c.get(&self.base_key))
            {
                let size = [width as usize, height as usize];
                let expected = size[0].saturating_mul(size[1]).saturating_mul(4);
                if size[0] > 0 && size[1] > 0 && base_rgba.len() == expected {
                    return Ok(LoadedPicture::Image(ColorImage::from_rgba_premultiplied(size, &base_rgba)));
                }
            }
            let (width, height, rgba) = self.render_base(cancel)?;
            let size = [width as usize, height as usize];
            let expected = size[0].saturating_mul(size[1]).saturating_mul(4);
            if size[0] == 0 || size[1] == 0 || rgba.len() != expected {
                return Err(LoadFailure::Unreadable);
            }
            if self.passes.is_empty() {
                return Ok(LoadedPicture::Image(texture_image(size, rgba)));
            }
            let mut dst_words = rgba.into_words();
            let dst_bytes = bytemuck::cast_slice_mut::<u32, u8>(&mut dst_words);
            for (multiply, pdf) in &self.passes {
                self.composite_pass(cancel, (width, height), *multiply, pdf, dst_bytes)?;
            }
            return Ok(LoadedPicture::Image(texture_image(size, Pixels::from(dst_words))));
        }
        let (width, height, base_rgba) = self.load_base(cancel)?;
        let size = [width as usize, height as usize];
        let expected_bytes = size[0].saturating_mul(size[1]).saturating_mul(4);
        if size[0] == 0 || size[1] == 0 || base_rgba.len() != expected_bytes {
            return Err(LoadFailure::Unreadable);
        }
        let mut dst_rgba = base_rgba.to_vec();
        for (multiply, pdf) in &self.passes {
            self.composite_pass(cancel, (width, height), *multiply, pdf, &mut dst_rgba)?;
        }
        Ok(LoadedPicture::Image(ColorImage::from_rgba_premultiplied(size, &dst_rgba)))
    }

    fn render_base(&self, cancel: &Cancel) -> Result<(u32, u32, Pixels), LoadFailure> {
        let base_config = RenderConfig { hide_comments: true, ..self.config.clone() };
        let req = RenderRequest {
            page: self.spec.page,
            kind: RequestKind::Pixels,
            tile: self.spec.tile,
            scale: self.spec.scale,
            tag: 0,
            preview: self.spec.effective_preview,
            extra_rotation: self.spec.rotation,
        };
        let out = self.runtime.render_blocking(&self.base_parsed, base_config, req, self.spec.priority, render_cancel(cancel));
        if out.status == RenderStatus::Cancelled || cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        if let Some(reports) = &self.reports {
            record_warnings(reports, self.spec.page, self.spec.tile.is_none(), &out.warnings);
        }
        if let Some(error) = out.error {
            log::warn!("page {}: {error}", self.spec.page + 1);
            if let Some(reports) = &self.reports {
                reports.error(self.spec.page, error.clone());
            }
            return Err(LoadFailure::Message(error));
        }
        if out.width == 0 || out.height == 0 {
            return Err(LoadFailure::Unreadable);
        }
        Ok((out.width, out.height, out.rgba))
    }

    fn load_base(&self, cancel: &Cancel) -> Result<(u32, u32, Arc<Pixels>), LoadFailure> {
        if let Some(cached) = self.base_cache.as_ref().and_then(|c| c.get(&self.base_key)) {
            return Ok(cached);
        }
        let (width, height, pixels) = self.render_base(cancel)?;
        let rgba = Arc::new(pixels);
        if let Some(cache) = &self.base_cache {
            cache.insert(self.base_key, width, height, Arc::clone(&rgba));
        }
        Ok((width, height, rgba))
    }

    fn composite_pass(&self, cancel: &Cancel, dims: (u32, u32), multiply: bool, pdf: &Arc<Vec<u8>>, dst_rgba: &mut [u8]) -> Result<(), LoadFailure> {
        if cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        let pass_handle = ParsedPdfHandle::deferred(Arc::clone(pdf), None);
        let pass_config = RenderConfig { hide_comments: false, transparent: !multiply, ..RenderConfig::default() }.on_screen();
        let pass_req = RenderRequest {
            page: 0,
            kind: RequestKind::Pixels,
            tile: self.spec.tile,
            scale: self.spec.scale,
            tag: 0,
            preview: self.spec.effective_preview,
            extra_rotation: self.spec.rotation,
        };
        let pass_out = self.runtime.render_blocking(&pass_handle, pass_config, pass_req, self.spec.priority, render_cancel(cancel));
        if pass_out.status == RenderStatus::Cancelled || cancel.is_cancelled() {
            return Err(LoadFailure::Missing);
        }
        if let Some(error) = pass_out.error {
            log::warn!("page {} comment layer: {error}", self.spec.page + 1);
            return Err(LoadFailure::Message(error));
        }
        if pass_out.width != dims.0 || pass_out.height != dims.1 || pass_out.rgba.len() != dst_rgba.len() {
            return Err(LoadFailure::Unreadable);
        }
        if multiply {
            composite_multiply_in_place(dst_rgba, &pass_out.rgba);
        } else {
            composite_source_over_premul(dst_rgba, &pass_out.rgba);
        }
        Ok(())
    }
}

fn hash_base_config(config: &RenderConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    config.layers.hash(&mut hasher);
    config.annotations.hash(&mut hasher);
    config.appearances.hash(&mut hasher);
    config.reading_colors.params.map(|p| (p.text, p.background, p.only_black, p.line_art)).hash(&mut hasher);
    config.jbig2_work.hash(&mut hasher);
    config.transparent.hash(&mut hasher);
    config.hide_watermarks.hash(&mut hasher);
    hasher.finish()
}

/// Exact PDF `/BM /Multiply` compositing of an opaque-white-backed `src` pass onto an opaque
/// `dst` RGBA buffer in place. Preserves pure `#000000` black text and leaves white `src` pixels
/// unchanged.
fn composite_multiply_in_place(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        if s[0] == 255 && s[1] == 255 && s[2] == 255 {
            d[3] = 255;
            continue;
        }
        d[0] = ((u16::from(d[0]) * u16::from(s[0]) + 127) / 255) as u8;
        d[1] = ((u16::from(d[1]) * u16::from(s[1]) + 127) / 255) as u8;
        d[2] = ((u16::from(d[2]) * u16::from(s[2]) + 127) / 255) as u8;
        d[3] = 255;
    }
}

/// Exact premultiplied Porter-Duff source-over compositing of a transparent-backed `src` pass
/// onto `dst` RGBA buffer in place.
fn composite_source_over_premul(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        let sa = s[3];
        if sa == 0 {
            continue;
        }
        if sa == 255 {
            *d = *s;
            continue;
        }
        let inv_a = u16::from(255 - sa);
        d[0] = s[0].saturating_add(((u16::from(d[0]) * inv_a + 127) / 255) as u8);
        d[1] = s[1].saturating_add(((u16::from(d[1]) * inv_a + 127) / 255) as u8);
        d[2] = s[2].saturating_add(((u16::from(d[2]) * inv_a + 127) / 255) as u8);
        d[3] = sa.saturating_add(((u16::from(d[3]) * inv_a + 127) / 255) as u8);
    }
}

fn record_warnings(reports: &RenderReports, page: usize, whole_page: bool, warnings: &[RenderWarning]) {
    if warnings.contains(&RenderWarning::ContentTruncated) {
        reports.cut(page);
    }
    // Every other warning is named too (#4340): a colour painted in a fallback colour,
    // a malformed indexed image, or a Type 3 font whose spacing came from its procedures.
    // The whole-page raster speaks for the page; a tile's warnings are not the page's.
    if whole_page {
        for warning in warnings.iter().copied().filter(|w| *w != RenderWarning::ContentTruncated) {
            reports.warn(page, warning);
        }
    }
}

impl PageSource for DocPages<'_> {
    fn sizes_stamp(&self) -> Option<u64> {
        Some(self.sizes_stamp)
    }

    fn page_revision(&self, page: usize) -> Option<PageRevision> {
        let (document, page) = self.revisions?.of(page);
        Some(PageRevision { document, page })
    }

    fn page_count(&self) -> usize {
        self.info.map_or(0, |i| i.pages.len())
    }

    fn page_size(&self, page: usize) -> Size {
        let Some(p) = self.info.and_then(|i| i.pages.get(page)) else { return Size::ZERO };
        let (w, h) = (f64::from(p.width), f64::from(p.height));
        if self.rotation % 180 == 90 { Size::new(h, w) } else { Size::new(w, h) }
    }

    fn page_label(&self, page: usize) -> String {
        self.info.and_then(|i| i.pages.get(page)).map_or_else(|| (page + 1).to_string(), |p| p.label.clone())
    }
}

impl ThumbSource<usize> for DocPages<'_> {
    fn revision(&self, key: &usize, request: &ThumbRequest) -> Revision {
        self.revision_of(*key, request, None)
    }

    fn render(&self, key: &usize, request: &ThumbRequest) -> ThumbRender {
        self.render_page(*key, request, None)
    }
}

impl ThumbSource<PrintPage> for DocPages<'_> {
    fn revision(&self, key: &PrintPage, request: &ThumbRequest) -> Revision {
        self.revision_of(key.page, request, Some(key.grayscale))
    }

    fn render(&self, key: &PrintPage, request: &ThumbRequest) -> ThumbRender {
        self.render_page(key.page, request, Some(key.grayscale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #4340: every warning a page's whole-page render reports is kept once per page, and a
    /// page's reports go together when its content changes.
    #[test]
    fn a_pages_render_warnings_are_kept_once_each() {
        let reports = RenderReports::default();
        reports.warn(0, RenderWarning::ColourFallback);
        reports.warn(0, RenderWarning::ColourFallback);
        reports.warn(0, RenderWarning::MalformedIndexedImage);
        reports.warn(1, RenderWarning::Type3WidthsMissing);
        reports.cut(0);
        assert_eq!(
            reports.warned_pages(),
            vec![(0, vec![RenderWarning::ColourFallback, RenderWarning::MalformedIndexedImage]), (1, vec![RenderWarning::Type3WidthsMissing])]
        );
        assert_eq!(reports.cut_pages(), vec![0], "content truncation keeps its own bar");
        reports.forget(0);
        assert_eq!(reports.warned_pages(), vec![(1, vec![RenderWarning::Type3WidthsMissing])]);
        reports.warn(0, RenderWarning::ColourFallback);
        reports.clear();
        assert!(reports.warned_pages().is_empty());
    }
    use crate::PdfCraftApp;
    use craft::host::{AppInfo, Host, ManualJobs, Wake};
    use egui_kittest::Harness;

    /// Runs frames and the queued jobs until every picture has landed.
    fn settle(h: &mut Harness<'static, PdfCraftApp>, jobs: &ManualJobs) {
        for _ in 0..40 {
            h.run_steps(1);
            if jobs.run_all() == 0 && !h.state().render_pending() {
                return;
            }
        }
        panic!("the pictures never settled");
    }

    #[test]
    fn organize_thumbnails_change_revision_on_rotation_and_document_switch() {
        let mut session = Session::new();
        let blank = session.create_blank(200.0, 300.0, 2).expect("two blank pages");
        let first = session.open_new("first.pdf", blank.clone()).expect("first document");
        let second = session.open_new("second.pdf", blank).expect("second document");
        let request = ThumbRequest::for_cell(96.0, 1.0);
        let revision = |session: &Session, id| DocPages::new(session, id).revision(&0usize, &request);
        let initial = revision(&session, first);
        assert_ne!(initial, revision(&session, second));
        session.apply(first, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }).expect("rotate first page");
        assert_ne!(initial, revision(&session, first));
        let large = ThumbRequest::for_cell(1024.0, 1.0);
        assert_ne!(
            DocPages::new(&session, first).revision(&0usize, &large),
            DocPages::new(&session, first).preview(true).revision(&0usize, &large),
            "preview and sharp renders at the same large side keep distinct revisions"
        );
        assert_ne!(
            DocPages::new(&session, first).revision(&0usize, &large),
            DocPages::new(&session, first).revision(&0usize, &large.preview(true)),
            "request.preview produces a distinct revision from sharp renders"
        );
    }

    #[test]
    fn doc_pages_sizes_stamp_tracks_document_edits_and_view_rotation() {
        let mut session = Session::new();
        let blank = session.create_blank(200.0, 300.0, 2).expect("two blank pages");
        let first = session.open_new("first.pdf", blank.clone()).expect("first document");
        let second = session.open_new("second.pdf", blank).expect("second document");
        let base = DocPages::new(&session, first).sizes_stamp();
        assert!(base.is_some());
        assert_eq!(base, DocPages::new(&session, first).sizes_stamp(), "unchanged document keeps the same stamp");
        assert_ne!(base, DocPages::new(&session, first).rotated(90).sizes_stamp(), "view rotation advances sizes_stamp");
        assert_ne!(base, DocPages::new(&session, second).sizes_stamp(), "different document has a distinct stamp");
        session.apply(first, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }).expect("rotate first page");
        assert_ne!(base, DocPages::new(&session, first).sizes_stamp(), "page edit advances sizes_stamp");
    }

    /// A page edit must queue a render for that page only and a document change one for every page: a wrong bump
    /// leaves a stale picture on screen with no error.
    #[test]
    fn a_page_edit_makes_its_picture_a_new_revision_and_leaves_the_others() {
        let jobs = Arc::new(ManualJobs::new());
        let queue = jobs.clone();
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
            crate::PdfCraftApp::install_runtime(&cc.egui_ctx);
            {
                let host = Host::builder(AppInfo { id: "pdfcraft", name: "PdfCraft", version: "0" }).jobs(queue.clone()).build();
                let services = crate::AppServices::new(
                    Wake::none(),
                    craft::platform::clipboard::Clipboard::new(craft::platform::clipboard::SystemClipboard::new()),
                    None,
                    None,
                    craft::platform::open::FileIntake::new(Wake::none()).0,
                    craft::platform::watch::FileWatch::new(Wake::none()).inline(),
                );
                let mut app = PdfCraftApp::with_host(Arc::new(host), services);
                let blank = app.session.create_blank(200.0, 300.0, 3).expect("a blank document");
                app.open_bytes(&egui::Context::default(), "three.pdf", None, blank.as_ref().clone()).expect("opens");
                app
            }
        });
        settle(&mut h, &jobs);
        // One frame queues what the change outdates; the jobs wait for the test to run them.
        h.state_mut().views[0].page_changed(1);
        h.run_steps(1);
        let edited = jobs.waiting();
        settle(&mut h, &jobs);
        let info = {
            let app = h.state();
            app.session.get(app.views[0].id).expect("the document").info.clone()
        };
        let ctx = h.ctx.clone();
        h.state_mut().views[0].document_changed(&ctx, &info);
        h.run_steps(1);
        let all = jobs.waiting();
        assert!(edited >= 1, "the edited page is rendered again");
        assert!(edited < all, "the other pages keep their pictures: {edited} jobs for one page, {all} for the document");
    }

    #[test]
    fn multiply_composite_preserves_black_text_and_tints_white_backdrop() {
        // Pixel 0: pure black text; Pixel 1: white backdrop; Pixel 2: mid-grey; Pixel 3: untouched area.
        let mut dst = vec![
            0, 0, 0, 255, // black text
            255, 255, 255, 255, // white page
            128, 128, 128, 255, // grey
            40, 80, 120, 255, // coloured graphic
        ];
        // Yellow highlight over first 3 pixels, untouched white on pixel 3.
        let src = vec![
            255, 255, 0, 255, // yellow
            255, 255, 0, 255, // yellow
            255, 255, 0, 255, // yellow
            255, 255, 255, 255, // untouched
        ];
        composite_multiply_in_place(&mut dst, &src);
        assert_eq!(&dst[0..4], &[0, 0, 0, 255], "pure black text stays #000000 under highlight");
        assert_eq!(&dst[4..8], &[255, 255, 0, 255], "white backdrop becomes yellow");
        assert_eq!(&dst[8..12], &[128, 128, 0, 255], "grey keeps red/green and drops blue");
        assert_eq!(&dst[12..16], &[40, 80, 120, 255], "white pass pixels are an exact identity");
    }

    #[test]
    fn source_over_premul_composite_keeps_transparent_and_overwrites_opaque() {
        let mut dst = vec![
            10, 20, 30, 255, // stays untouched under transparent pass
            10, 20, 30, 255, // overwritten by opaque pass
            255, 255, 255, 255, // blended under 50% premultiplied red
        ];
        let src = vec![
            0, 0, 0, 0, // transparent
            200, 100, 50, 255, // opaque
            128, 0, 0, 128, // ~50% premultiplied red
        ];
        composite_source_over_premul(&mut dst, &src);
        assert_eq!(&dst[0..4], &[10, 20, 30, 255], "transparent pass leaves base pixels untouched");
        assert_eq!(&dst[4..8], &[200, 100, 50, 255], "opaque pass overwrites cleanly");
        assert_eq!(&dst[8..12], &[255, 127, 127, 255], "semi-transparent premultiplied red blends over white");
    }

    #[test]
    fn page_revisions_comment_bumps_keep_base_revision_unchanged() {
        let mut rev = PageRevisions::default();
        let base0 = rev.base_of(0);
        let all0 = rev.of(0);
        let all1 = rev.of(1);

        rev.bump_comment(0);
        assert_eq!(rev.base_of(0), base0, "comment bump does not invalidate base raster");
        assert_ne!(rev.of(0), all0, "comment bump advances combined page revision");
        assert_eq!(rev.of(1), all1, "other pages stay untouched");

        let after_p0 = rev.of(0);
        rev.bump_all_comments();
        assert_eq!(rev.base_of(0), base0, "doc-wide comment bump keeps base revision hot");
        assert_ne!(rev.of(0), after_p0);
        assert_ne!(rev.of(1), all1);

        rev.bump(0);
        assert_ne!(rev.base_of(0), base0, "base bump invalidates base raster");
    }

    #[test]
    fn base_raster_cache_evicts_least_recently_used_and_forgets_pages() {
        let mut session = Session::new();
        let blank = session.create_blank(100.0, 100.0, 1).expect("blank");
        let doc_id = session.open_new("lru.pdf", blank).expect("open");
        let cache = BaseRasterCache::default();
        let key =
            |page: usize| BaseRasterKey { doc_id, page, base_rev: (0, 0), side: 512, region_bits: None, rotation: 0, preview: false, layers_hash: 0 };
        let px = Arc::new(Pixels::from(vec![0xff_ff_ff_ff_u32]));
        for p in 0..BASE_RASTER_MAX_ENTRIES {
            cache.insert(key(p), 1, 1, Arc::clone(&px));
        }
        // Touch page 0 so page 1 becomes least recently used.
        assert!(cache.get(&key(0)).is_some());
        cache.insert(key(BASE_RASTER_MAX_ENTRIES), 1, 1, Arc::clone(&px));
        assert!(cache.get(&key(0)).is_some(), "recently used page 0 stays cached");
        assert!(cache.get(&key(1)).is_none(), "least recently used page 1 was evicted");
        cache.forget_page(0);
        assert!(cache.get(&key(0)).is_none(), "forgotten page is removed");
        cache.clear();
        assert!(cache.get(&key(BASE_RASTER_MAX_ENTRIES)).is_none(), "clear drops all entries");
    }

    #[test]
    fn doc_pages_priority_mapping_keeps_revisions_shared_and_ranks_visible_above_prefetch() {
        let mut session = Session::new();
        let blank = session.create_blank(200.0, 300.0, 1).expect("blank page");
        let doc_id = session.open_new("prio.pdf", blank).expect("open doc");
        let doc_pages = DocPages::new(&session, doc_id);
        let thumb_pages = DocPages::new(&session, doc_id).preview(true);

        let visible_sharp = ThumbRequest::exact(1024.0, 1.0).priority(Priority::VISIBLE);
        let near_sharp = visible_sharp.priority(Priority::NEAR);
        let visible_preview = ThumbRequest::for_cell(1280.0, 1.0).preview(true).priority(Priority::VISIBLE);
        let near_preview = visible_preview.priority(Priority::NEAR);
        let region = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(0.5, 0.5));
        let visible_tile = ThumbRequest::exact(512.0, 1.0).region(region).priority(Priority::VISIBLE);
        let near_tile = visible_tile.priority(Priority::NEAR);

        assert_eq!(
            doc_pages.revision(&0usize, &visible_sharp),
            doc_pages.revision(&0usize, &near_sharp),
            "priority must not alter the texture cache revision"
        );
        assert_eq!(
            doc_pages.revision(&0usize, &visible_preview),
            doc_pages.revision(&0usize, &near_preview),
            "preview priority must not alter the texture cache revision"
        );

        let prio_vis = doc_pages.page_render_spec(0, &visible_sharp, None).expect("visible sharp spec").priority;
        let prio_vis_preview = doc_pages.page_render_spec(0, &visible_preview, None).expect("visible preview spec").priority;
        let prio_tile = doc_pages.page_render_spec(0, &visible_tile, None).expect("visible tile spec").priority;
        let prio_near_sharp = doc_pages.page_render_spec(0, &near_sharp, None).expect("near sharp spec").priority;
        let prio_near_tile = doc_pages.page_render_spec(0, &near_tile, None).expect("near tile spec").priority;
        let prio_near_preview = doc_pages.page_render_spec(0, &near_preview, None).expect("near preview spec").priority;
        let prio_sidebar = thumb_pages.page_render_spec(0, &visible_sharp, None).expect("sidebar thumb spec").priority;

        assert_eq!(prio_vis, RenderPriority::Visible);
        assert_eq!(prio_vis_preview, RenderPriority::VisiblePreview);
        assert_eq!(prio_tile, RenderPriority::Tile);
        assert_eq!(prio_near_sharp, RenderPriority::Prefetch);
        assert_eq!(prio_near_tile, RenderPriority::Prefetch);
        assert_eq!(prio_near_preview, RenderPriority::Thumbnail);
        assert_eq!(prio_sidebar, RenderPriority::Thumbnail);
        assert!(prio_vis > prio_vis_preview && prio_vis_preview > prio_tile && prio_tile > prio_near_sharp && prio_near_sharp > prio_near_preview);
    }
}
