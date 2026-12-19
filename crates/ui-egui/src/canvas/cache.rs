// PLAN: `craft::text::find::FindMatches` needs the facade's `text` feature and craft-text's `find` feature in the app's Cargo.toml (pdf-hub-w1 owns the manifest); every other error here is a `DocView` field (`view`, `placed`, `revisions`, `reports`, `text_queue`, `text`) that pdf-canvas-w8's `DocView` hunk adds
use craft::host::queue::{Cancel, JobQueue, Priority, QueueCounts};
use craft::text::find::FindMatches;
use craft::ui::primitives::textures::TextureState;
use pdfcraft_engine::{EditImpact, TouchedPages};
use pdfcraft_render::{ParsedPdfHandle, RenderConfig, RenderPriority, RenderRuntime, RenderStatus};

use super::{Arc, Color32, DocView, HashSet, PT, PageText, RenderRequest, RequestKind, TextLink};

/// At most this many text layers are cached beyond visible, selected and matched pages.
/// Text layers are glyph structs, far smaller than rasters.
pub(super) const MAX_CACHED_TEXT_PAGES: usize = 24;

/// Pages whose raster would exceed this many device pixels on a side are drawn in tiles.
pub(crate) const TILE_THRESHOLD: f32 = 4096.0;

/// Longest side of the backdrop drawn under tiles, and of a live page preview (signature drag).
pub(crate) const BASE_SIDE: f32 = 2048.0;

/// Per-view text-layer demand state kept on [`DocView::session`]: tracks the last demanded page
/// slices so [`DocView::want_text`] cancels scrolled-past background jobs without reprioritizing
/// unnecessarily on steady frames, and remembers cancelled-but-still-winding-down running pages so
/// scrolling back immediately queues a fresh read.
#[derive(Clone, Default)]
pub(crate) struct InlineTextRenderer {
    last_visible: Vec<usize>,
    last_rest: Vec<usize>,
    has_demand: bool,
    cancelled_running: HashSet<usize>,
}

impl InlineTextRenderer {
    fn matches_demand(&self, visible: &[usize], rest: &[usize]) -> bool {
        self.has_demand && self.last_visible.as_slice() == visible && self.last_rest.as_slice() == rest
    }

    fn set_demand(&mut self, visible: &[usize], rest: &[usize]) {
        self.last_visible.clear();
        self.last_visible.extend_from_slice(visible);
        self.last_rest.clear();
        self.last_rest.extend_from_slice(rest);
        self.has_demand = true;
    }

    fn clear_demand(&mut self) {
        self.last_visible.clear();
        self.last_rest.clear();
        self.has_demand = false;
    }

    fn note_dropped(&mut self, queue: &JobQueue<usize, TextOutcome>, dropped: Vec<usize>) {
        for page in dropped {
            if queue.contains(&page) {
                self.cancelled_running.insert(page);
            }
        }
    }

    fn prune_cancelled(&mut self, queue: &JobQueue<usize, TextOutcome>) {
        if !self.cancelled_running.is_empty() {
            self.cancelled_running.retain(|page| queue.contains(page));
        }
    }

    fn is_cancelled_running(&self, page: usize) -> bool {
        self.cancelled_running.contains(&page)
    }

    fn clear_cancelled(&mut self, page: usize) {
        self.cancelled_running.remove(&page);
    }
}

/// Lookup set over demanded page indices: scans small slices directly with zero heap allocation
/// and builds an O(1) bit-mask for large sets (such as a document-wide Find pass).
enum PageDemand<'a> {
    Small(&'a [usize]),
    Mask(Vec<bool>),
}

impl<'a> PageDemand<'a> {
    fn new(pages: &'a [usize], page_count: usize) -> Self {
        if pages.len() <= 16 {
            Self::Small(pages)
        } else {
            let mut mask = vec![false; page_count];
            for &p in pages {
                if let Some(slot) = mask.get_mut(p) {
                    *slot = true;
                }
            }
            Self::Mask(mask)
        }
    }

    fn contains(&self, page: usize) -> bool {
        match self {
            Self::Small(pages) => pages.contains(&page),
            Self::Mask(mask) => mask.get(page).copied().unwrap_or(false),
        }
    }
}

/// Re-ranks queued/running text jobs to match `(visible, rest)` and cancels any page no longer
/// demanded, returning the dropped keys so still-winding-down running pages can be tracked.
fn sync_text_demand(queue: &JobQueue<usize, TextOutcome>, page_count: usize, visible: &[usize], rest: &[usize]) -> Vec<usize> {
    let visible_set = PageDemand::new(visible, page_count);
    let rest_set = PageDemand::new(rest, page_count);
    queue.reprioritize(|key, _| {
        let page = *key;
        if page >= page_count {
            None
        } else if visible_set.contains(page) {
            Some(Priority::VISIBLE)
        } else if rest_set.contains(page) {
            Some(Priority::BACKGROUND)
        } else {
            None
        }
    })
}

fn extract_page_text(runtime: &RenderRuntime, parsed: &ParsedPdfHandle, config: RenderConfig, page: usize, cancel: &Cancel) -> TextOutcome {
    if cancel.is_cancelled() {
        return TextOutcome::Cancelled;
    }
    let request = RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() };
    let render_cancel = super::pictures::render_cancel(cancel);
    let out = runtime.render_blocking(parsed, config, request, RenderPriority::Text, render_cancel);
    if out.status == RenderStatus::Cancelled || cancel.is_cancelled() {
        return TextOutcome::Cancelled;
    }
    let cut = out.warnings.contains(&pdfcraft_render::RenderWarning::ContentTruncated);
    match (out.status, out.text) {
        (RenderStatus::Ok, Some(text)) => TextOutcome::Ready { text, cut },
        (_, _) => TextOutcome::Failed { error: out.error, cut },
    }
}

/// What a text-layer job found: the layer, why there is none, or cancellation before completion.
pub(crate) enum TextOutcome {
    Ready { text: Arc<PageText>, cut: bool },
    Failed { error: Option<String>, cut: bool },
    Cancelled,
}

impl DocView {
    /// Pages whose content was cut at the renderer's limits, so part of each is not drawn and
    /// its text is incomplete (#623; for automation; 0-based, in order).
    pub fn cut_pages(&self) -> Vec<usize> {
        self.reports.cut_pages()
    }

    /// Pages that could not be rendered, with the reason (for automation; 0-based pages, in order).
    pub fn page_errors(&self) -> Vec<(usize, String)> {
        self.reports.errors()
    }

    /// Whether a text layer, a background or a page picture is still on its way.
    pub fn render_pending(&self) -> bool {
        self.session.text_queue.as_ref().is_some_and(|queue| queue.counts() != QueueCounts::default())
            || self.session.text_background.pending()
            || self.session.move_background.pending()
            || self.session.placed.iter().any(|p| matches!(p.picture, TextureState::Loading { .. } | TextureState::Missing))
    }

    /// Re-render every page and text layer (the document's appearance changed, e.g. a layer
    /// was toggled). Out-of-date pictures stay on screen until their replacements arrive, so the
    /// view never flashes blank.
    pub fn invalidate_content(&mut self) {
        // Undo, redo and other document-wide changes: a released drawing's preview would be a ghost.
        self.session.comments.settling.clear();
        self.revisions.bump_all();
        self.base_rasters.clear();
        self.session.forms.unbaked.clear();
        self.invalidate_all_texts();
        self.reports.clear();
    }

    /// Only comment visibility changed (View ▸ Hide all comments): re-composite every page over
    /// its cached base raster without re-rasterizing base pages or re-extracting text.
    pub fn hide_comments_changed(&mut self) {
        self.revisions.bump_all_comments();
    }

    /// Only `page` changed (a comment or content edit on one page): re-render that page and
    /// re-read its text, keep everything else.
    pub fn page_changed(&mut self, page: usize) {
        self.revisions.bump(page);
        self.base_rasters.forget_page(page);
        self.session.texts.remove(&page);
        self.session.text_failed.remove(&page);
        self.session.text_links.remove(&page);
        if let Some(queue) = &self.session.text_queue {
            let dropped = queue.reprioritize(|key, priority| (*key != page).then_some(priority));
            self.session.text_renderer.note_dropped(queue, dropped);
        }
        self.reports.forget(page);
        // The page's old warnings are gone, so a reader's dismissal of them no longer covers the
        // page: a warning found after the edit must be named, not stay hidden (#4340 review).
        self.warn_notice_dismissed.remove(&page);
        if self.session.text.selection.as_ref().is_some_and(|s| s.pages().contains(&page)) {
            // With the marks a tool waits to make on it (#5017 review).
            self.session.text.selection = None;
            self.session.marks_waiting = None;
        }
    }

    /// Applies the fine-grained [`EditImpact`] of an edit, undo, or redo so base page rasters and
    /// text layers stay hot whenever they were not invalidated.
    pub fn apply_edit_impact(
        &mut self,
        ctx: &egui::Context,
        info: &pdfcraft_render::DocInfo,
        impact: &EditImpact,
        annots_before: Option<&[pdfcraft_render::Annotation]>,
    ) {
        self.comments_cache = None;
        self.bookmarks_cache = None;
        self.bookmarks_follow_index = None;
        self.bookmarks_followed = None;
        self.ui_index.invalidate();
        let geometry_changed =
            self.page_count != info.pages.len() || info.pages.iter().zip(&self.page_sizes).any(|(p, &(w, h))| p.width != w || p.height != h);
        if impact.structure_changed || geometry_changed || (matches!(impact.touched, TouchedPages::All) && impact.base_visual_changed) {
            self.document_changed(ctx, info);
            return;
        }
        if let (Some((page, index)), Some(before)) = (impact.deleted_annotation, annots_before) {
            self.session.comments.annotation_deleted(before, info, (page, index));
        } else {
            self.session.comments.document_changed(info);
        }
        if !impact.base_visual_changed && !impact.comment_visual_changed && !impact.text_layer_changed {
            return;
        }
        self.apply_touched_impact(impact);
    }

    fn apply_touched_impact(&mut self, impact: &EditImpact) {
        match &impact.touched {
            TouchedPages::None => {}
            TouchedPages::All => {
                if impact.comment_visual_changed {
                    self.revisions.bump_all_comments();
                }
                if impact.text_layer_changed {
                    self.invalidate_all_texts();
                }
            }
            TouchedPages::Pages(pages) => {
                if impact.base_visual_changed {
                    for &page in pages {
                        self.revisions.bump(page);
                        self.base_rasters.forget_page(page);
                        self.reports.forget(page);
                        self.warn_notice_dismissed.remove(&page);
                    }
                } else if impact.comment_visual_changed {
                    for &page in pages {
                        self.revisions.bump_comment(page);
                    }
                }
                if impact.text_layer_changed {
                    self.invalidate_pages_text(pages);
                }
            }
        }
    }

    fn invalidate_all_texts(&mut self) {
        self.session.texts.clear();
        self.session.text_failed.clear();
        self.session.text_links.clear();
        if let Some(queue) = &self.session.text_queue {
            let dropped = queue.reprioritize(|_, _| None);
            self.session.text_renderer.note_dropped(queue, dropped);
        }
        self.session.text_renderer.clear_demand();
        // Marks a tool waits to make go with the selection: its glyphs may name other text now.
        self.session.text.selection = None;
        self.session.marks_waiting = None;
        self.session.all_text = false;
        // A content change is not reader navigation: keep the automatic anchor so the
        // re-extracted layers still follow it, and keep `follow_ended` so a reader who already
        // took over stays in control. `document_changed` clamps `current`; if the view no longer
        // sits where the automatic choice left it, `follow_page` ends it.
        let current = self.current();
        if let Some(f) = self.find.as_mut() {
            f.matches = FindMatches::new(current);
        }
    }

    fn invalidate_pages_text(&mut self, pages: &[usize]) {
        if pages.is_empty() {
            return;
        }
        if let Some(queue) = &self.session.text_queue {
            let dropped = queue.reprioritize(|key, priority| (!pages.contains(key)).then_some(priority));
            self.session.text_renderer.note_dropped(queue, dropped);
        }
        for &page in pages {
            self.session.texts.remove(&page);
            self.session.text_failed.remove(&page);
            self.session.text_links.remove(&page);
            if self.session.text.selection.as_ref().is_some_and(|s| s.pages().contains(&page)) {
                // With the marks a tool waits to make on it (#5017 review).
                self.session.text.selection = None;
                self.session.marks_waiting = None;
            }
        }
        self.session.all_text = false;
    }

    /// Finds the addresses written as plain text on `page` (#4207): once per text layer, and only
    /// once the page's text is known. The addresses of text layers that were dropped or replaced
    /// are forgotten.
    pub(crate) fn refresh_text_links(&mut self, page: usize) {
        let texts = &self.session.texts;
        self.session.text_links.retain(|p, (t, _)| texts.get(p).is_some_and(|current| Arc::ptr_eq(current, t)));
        if self.session.text_links.contains_key(&page) {
            return;
        }
        if let Some(text) = self.session.texts.get(&page).cloned() {
            let found: Arc<[TextLink]> = pdfcraft_engine::text_links::find_text_links(&text).into();
            self.session.text_links.insert(page, (text, found));
        }
    }

    /// Whether `page`'s text layer has arrived from the renderer. Selecting text, the I-beam and
    /// find matches on a page all wait for it (tests and automation).
    pub fn has_page_text(&self, page: usize) -> bool {
        self.session.texts.contains_key(&page)
    }

    /// Install completed layers and update their Find matches.
    fn drain_text_results(&mut self) {
        while let Some(done) = self.session.text_queue.as_ref().and_then(|queue| queue.try_recv()) {
            let page = done.key;
            match done.result {
                TextOutcome::Cancelled => {}
                TextOutcome::Ready { text, cut } => {
                    // Whether drawn or read for its text, a page cut at the limits is named (#623).
                    if cut {
                        self.reports.cut(page);
                    }
                    self.session.texts.insert(page, text);
                    self.refresh_find_page(page);
                }
                TextOutcome::Failed { error, cut } => {
                    if cut {
                        self.reports.cut(page);
                    }
                    log::warn!("page {} text: {}", page + 1, error.unwrap_or_default());
                    self.session.text_failed.insert(page);
                    if let Some(f) = self.find.as_mut() {
                        f.matches.set_page(page, Vec::new());
                    }
                }
            }
        }
    }

    /// The text-layer step of a pass: takes the layers the jobs have finished (every result is for the current
    /// content: a change drops the jobs it outdates, so their results are never delivered), then asks for the ones the
    /// pass needs: the `visible` pages first, then `rest` in the order given (the selection's pages, and while a search
    /// runs every page from the current one on). Pages whose layer is held, failed or already on its way are not asked
    /// again, so calling it every pass submits nothing new. The queue's own wake asks for the pass a result needs.
    ///
    /// With `run_inline` (the web, whose queue has no lanes) the pass reads one layer itself instead: it asks for the
    /// first page the demand still lacks, nothing behind it, so a page scrolled into view goes before a search's older
    /// demand; reads it on the calling thread with the view's [`InlineTextRenderer`]; and installs it before returning,
    /// so an edit later in the pass drops it like any held layer. The read's wake asks for the next pass while demand
    /// is left. Without it the pages go to the queue's lanes, as many as the pass asks for.
    pub(super) fn want_text(&mut self, session: &pdfcraft_engine::Session, visible: &[usize], rest: &[usize], run_inline: bool) {
        self.drain_text_results();
        self.retain_text_layers(visible);
        let Some(doc) = session.get(self.id) else { return };
        let Some(queue) = self.session.text_queue.as_ref() else { return };
        self.session.text_renderer.prune_cancelled(queue);
        let counts = queue.counts();
        let mut demand_synced = false;
        if counts.queued + counts.running > 0 && !self.session.text_renderer.matches_demand(visible, rest) {
            let dropped = sync_text_demand(queue, self.page_count, visible, rest);
            self.session.text_renderer.note_dropped(queue, dropped);
            demand_synced = true;
        }
        let mut parsed: Option<ParsedPdfHandle> = None;
        let runtime = session.render_runtime();
        let config = session.render_config(self.id).unwrap_or_default();
        let ranked = visible.iter().map(|p| (*p, Priority::VISIBLE)).chain(rest.iter().map(|p| (*p, Priority::BACKGROUND)));
        let mut submitted = false;
        for (page, priority) in ranked {
            let already_queued = queue.contains(&page) && !self.session.text_renderer.is_cancelled_running(page);
            if page >= self.page_count || self.session.texts.contains_key(&page) || self.session.text_failed.contains(&page) || already_queued {
                continue;
            }
            let parsed = parsed.get_or_insert_with(|| if doc.uses_layered_comments() { doc.base_parsed().clone() } else { doc.parsed() }).clone();
            let (runtime, config) = (runtime.clone(), config.clone());
            queue.submit(page, priority, move |cancel| extract_page_text(&runtime, &parsed, config, page, cancel));
            self.session.text_renderer.clear_cancelled(page);
            submitted = true;
            // No lane will pick up a second web request. Let fresh visible demand lead next pass.
            if run_inline {
                break;
            }
        }
        // The inline result wakes the next pass. Install it now so a later edit can invalidate it.
        if run_inline {
            queue.run_inline(1);
        }
        if demand_synced || submitted {
            self.session.text_renderer.set_demand(visible, rest);
        }
        if run_inline {
            self.drain_text_results();
        }
    }

    /// Drop text layers nothing can still need. Keep visible, selected and the active match's page
    /// plus the nearest prefetch window; evicted pages re-extract on revisit. (Count window only:
    /// unlike pictures there is no byte budget here.) Document-wide search runs against compact
    /// [`super::search_coord::SearchIndex`] pages, so full [`PageText`] layers stay strictly
    /// bounded even during active Ctrl+F across thousands of pages. Failures are never evicted:
    /// they cost nothing to remember, and evicting one would re-request and re-fail it every pass.
    fn retain_text_layers(&mut self, visible: &[usize]) {
        if self.session.texts.len() <= MAX_CACHED_TEXT_PAGES {
            return;
        }
        let mut keep: HashSet<usize> = visible.iter().copied().collect();
        if let Some(s) = self.session.text.selection.as_ref() {
            keep.extend(s.pages());
        }
        if let Some(m) = self.find.as_ref().and_then(|f| f.matches.current_match()) {
            keep.insert(m.page);
        }
        let mut rest: Vec<usize> = self.session.texts.keys().filter(|p| !keep.contains(*p)).copied().collect();
        let current = self.current();
        rest.sort_by_key(|p| p.abs_diff(current));
        let budget = MAX_CACHED_TEXT_PAGES.saturating_sub(keep.len());
        keep.extend(rest.into_iter().take(budget));
        self.session.texts.retain(|p, _| keep.contains(p));
    }

    /// Device scale of a page raster: exactly the device scale, as a raster at any other scale is
    /// resampled on screen, which blurs every line and glyph (#260).
    pub(super) fn render_scale(&self, ppp: f32) -> f32 {
        self.view.zoom as f32 * PT * ppp
    }
}

/// A rendered raster as texture data. Its words are premultiplied RGBA bytes, exactly
/// `Color32`s, so the renderer's buffer becomes the image without a copy on the UI thread.
pub(crate) fn texture_image(size: [usize; 2], pixels: pdfcraft_render::Pixels) -> egui::ColorImage {
    match bytemuck::allocation::try_cast_vec::<u32, Color32>(pixels.into_words()) {
        Ok(px) if px.len() == size[0].saturating_mul(size[1]) => egui::ColorImage::new(size, px),
        Ok(px) => egui::ColorImage::from_rgba_premultiplied(size, bytemuck::cast_slice(&px)),
        Err((_, words)) => egui::ColorImage::from_rgba_premultiplied(size, bytemuck::cast_slice(&words)),
    }
}

/// A luminance preview for a monochrome print. `Color32` stores premultiplied pixels, so a
/// non-opaque colour's alpha is restored after multiplying the unmultiplied RGB by its
/// luminance. This uses the display gamma-space weights users expect in editors/print dialogs,
/// not the linear-light coefficients of a colour-managed render.
pub(super) fn grayscale(mut img: egui::ColorImage) -> egui::ColorImage {
    for c in img.pixels.iter_mut() {
        let a = c.a();
        let luminance = f32::from(c.r()) * 0.299_f32 + f32::from(c.g()) * 0.587_f32 + f32::from(c.b()) * 0.114_f32;
        let gray = if a == 0 || a == 255 {
            luminance.round() as u8
        } else {
            // Unmultiply first, so translucent content keeps its paper-relative luminance.
            let f = f32::from(a) / 255.0;
            let un = [f32::from(c.r()) / f, f32::from(c.g()) / f, f32::from(c.b()) / f];
            let l = un[0] * 0.299_f32 + un[1] * 0.587_f32 + un[2] * 0.114_f32;
            (f * l).round() as u8
        };
        *c = Color32::from_rgba_premultiplied(gray, gray, gray, a);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::{Arc, JobQueue, Priority, TextOutcome, sync_text_demand};
    use craft::host::queue::QueueOptions;
    use craft::host::{InlineJobs, Wake};

    #[test]
    fn sync_text_demand_cancels_scrolled_past_jobs_and_keeps_demanded_ones() {
        let queue: JobQueue<usize, TextOutcome> = JobQueue::new(Arc::new(InlineJobs), Wake::none(), QueueOptions { lanes: 0, ..Default::default() });
        for page in [0, 1, 2, 20] {
            queue.submit(page, Priority::VISIBLE, |_| TextOutcome::Cancelled);
        }
        let dropped = sync_text_demand(&queue, 40, &[3, 4], &[2]);
        assert!(dropped.contains(&0) && dropped.contains(&1) && dropped.contains(&20));
        assert!(!queue.contains(&0) && !queue.contains(&1) && !queue.contains(&20));
        assert!(queue.contains(&2), "demanded background page stays queued");

        // Exercise the bit-mask branch (> 16 pages in `rest`).
        for page in 5..30 {
            queue.submit(page, Priority::BACKGROUND, |_| TextOutcome::Cancelled);
        }
        let large_rest: Vec<usize> = (10..30).collect();
        let dropped = sync_text_demand(&queue, 40, &[2], &large_rest);
        assert!(dropped.contains(&5) && dropped.contains(&9));
        assert!(queue.contains(&2) && queue.contains(&10) && queue.contains(&29));
        assert!(!queue.contains(&5) && !queue.contains(&9));

        let dropped = sync_text_demand(&queue, 40, &[], &[]);
        assert!(!dropped.is_empty());
        assert_eq!(queue.counts().queued, 0);
    }
}
