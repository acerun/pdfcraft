// PLAN: the `craft` dependency in crates/ui-egui/Cargo.toml needs the `text` feature for `craft::text` (owner: pdf-hub-w1).
use craft::behavior::kurbo::Point;
use craft::behavior::overlay::Align;
use craft::host::Wake;
use craft::pages::ui::{PageTexts as _, PlacedPage, TextMark, TextSelection};
use craft::text::find::{FindMatches, FindOptions};
use craft::text::ui::find::{FindBar, FindBarState, FindRequest};
use craft::ui::canvas_controls::TaskBar;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use pdfcraft_render::PageText;

use super::search_coord::{SearchBatch, SearchIndex, SearchParams, SyncOutcome};
use super::{DocView, Rect, ViewAction};

fn escape_id() -> egui::Id {
    egui::Id::unique("pdfcraft-escape-in-frame")
}

/// Notes the frame of an Escape press seen in the raw input, before the runtime and the find bar's field take it.
/// The runtime can hold the press back (after a click into the field, say), so `find_bar` still counts it for the
/// next two frames. Frames, not passes: one frame can run several passes.
pub(crate) fn note_escape(ctx: &egui::Context, pressed: bool) {
    if pressed {
        let frame = ctx.cumulative_frame_nr();
        ctx.data_mut(|d| d.insert_temp(escape_id(), frame));
    }
}

fn escape_in_frame(ctx: &egui::Context) -> bool {
    let seen = ctx.data(|d| d.get_temp::<u64>(escape_id()));
    seen.is_some_and(|at| ctx.cumulative_frame_nr().saturating_sub(at) <= 2)
}

/// The find bar (⌘F): query, matches across the document, current match.
#[derive(Default)]
pub struct Find {
    pub query: String,
    /// Find options (Acrobat's: case-sensitive, whole words only).
    pub options: FindOptions,
    /// The matches in document order and the current one; it owns following the search's start page.
    pub matches: FindMatches,
    /// Whether the bar was just asked for (⌘F, Advanced Search), so its field takes the keyboard.
    pub bar: FindBarState,
    /// The query the matches belong to.
    pub case_query: String,
    /// Shown in the Search panel (Advanced Search) instead of the find bar.
    pub in_panel: bool,
    /// Find and replace (in Edit text mode): the Replace row shows, with what replaces a match.
    pub replacing: bool,
    pub replacement: String,
    /// The selection the search was last taken from (⌘F with text selected), so pressing it again
    /// does not take it over what was typed since.
    pub taken: Option<TextSelection>,
    /// Where the find bar was drawn last pass: a click on its arrows reaches the app as a command, and split view
    /// sends it to the pane whose bar the pointer was on.
    pub bar_rect: Option<egui::Rect>,
    /// The pass [`Find::bar_rect`] was drawn in: a tab in the background keeps the rect from when it was last shown,
    /// so only the bars drawn in the latest pass take a click.
    pub bar_pass: u64,
    /// Monotonic counter bumped whenever `matches` changes (invalidates the Search panel row cache).
    pub(crate) matches_gen: u64,
    /// Monotonic counter bumped whenever a fresh document-wide search must be dispatched.
    pub(crate) search_epoch: u64,
    /// Page of the current match awaiting its `PageText` to centre pixel-accurately in the viewport.
    pub(crate) pending_flash: Option<usize>,
    /// Last `(matches_gen, current)` revealed in the Search panel so keyboard/button stepping
    /// scrolls the active result into view once without fighting manual wheel scrolling.
    pub(crate) last_revealed_match: Option<(u64, Option<usize>)>,
}

impl Find {
    /// The matches as highlights for the page view's text marks, the current one stronger.
    pub fn marks(&self) -> Vec<TextMark> {
        let current = self.matches.current_match();
        let mut out = Vec::with_capacity(self.matches.len());
        for (_, page_matches) in self.matches.pages_with_matches() {
            for m in page_matches {
                out.push(TextMark::new(m.page, m.range.clone(), current.is_some_and(|c| std::ptr::eq(c, m))));
            }
        }
        out
    }

    /// The matches on `page` alone, found in O(log P + K_page) without flattening all matches.
    pub fn marks_on(&self, page: usize) -> Vec<TextMark> {
        let mut marks = Vec::new();
        self.extend_marks_on(page, &mut marks);
        marks
    }

    /// Appends the matches on `page` into `out` in O(log P + K_page) without flattening all matches.
    pub(crate) fn extend_marks_on(&self, page: usize, out: &mut Vec<TextMark>) {
        let page_matches = self.matches.page_matches(page);
        if page_matches.is_empty() {
            return;
        }
        let current = self.matches.current_match().filter(|m| m.page == page);
        out.reserve(page_matches.len());
        for m in page_matches {
            out.push(TextMark::new(m.page, m.range.clone(), current.is_some_and(|c| std::ptr::eq(c, m))));
        }
    }

    /// Builds highlight marks for only the currently visible `pages`, avoiding cloning off-screen matches.
    pub(crate) fn marks_for_pages(&self, pages: &[PlacedPage]) -> Vec<TextMark> {
        if let [only] = pages {
            return self.marks_on(only.page);
        }
        let mut marks = Vec::new();
        for placed in pages {
            self.extend_marks_on(placed.page, &mut marks);
        }
        marks
    }
}

/// Scans already-indexed non-resident pages of a small document (`<= 32` pages) synchronously.
fn scan_small_index(f: &mut Find, index: &SearchIndex, resident: &HashMap<usize, Arc<PageText>>) -> bool {
    if index.len() > 32 {
        return false;
    }
    let mut updates = Vec::new();
    for p in 0..index.len() {
        if resident.contains_key(&p) {
            continue;
        }
        if let Some(sp) = index.get(p) {
            let found = sp.find_opts(&f.case_query, f.options.match_case, f.options.whole_word, usize::MAX);
            if !found.is_empty() {
                updates.push((p, found));
            }
        }
    }
    !updates.is_empty() && f.matches.set_pages_batch(updates)
}

/// Whether `matches` already holds the exact `ranges` for `page`, in O(log P + K_page) without flattening.
fn page_matches_equal(matches: &FindMatches, page: usize, ranges: &[Range<usize>]) -> bool {
    let slice = matches.page_matches(page);
    slice.len() == ranges.len() && slice.iter().zip(ranges).all(|(m, r)| m.range == *r)
}

/// The longest selection ⌘F takes as the search text, in characters: a selection past a few
/// lines is not something one looks for.
const FIND_PHRASE_MAX: usize = 200;

/// `selected` as a search phrase: its lines and runs of spaces become single spaces, so the
/// one-line find field shows what the page reads as; but no space where the page search reads
/// none at a line end (between Chinese or Japanese characters, after a soft hyphen). `None` for
/// nothing but white space, and for a selection too long to be a search (a Select All).
pub(super) fn find_phrase(selected: &str) -> Option<String> {
    let phrase = pdfcraft_render::text::query_of_lines(selected);
    (!phrase.is_empty() && phrase.chars().count() <= FIND_PHRASE_MAX).then_some(phrase)
}

impl DocView {
    /// Open the find bar (or focus it if already open).
    pub fn open_find(&mut self) {
        let f = self.find.get_or_insert_with(Find::default);
        f.bar.open();
    }

    /// Open the find bar with its Replace row (Edit text mode shows it): the Find field takes the
    /// keyboard while it is empty, else the Replace field.
    pub fn open_replace(&mut self) {
        let f = self.find.get_or_insert_with(Find::default);
        f.in_panel = false;
        f.replacing = true;
        f.bar.open_replace();
    }

    /// ⌘F: [`Self::open_find`], with the text selected in the document as the search, run at
    /// once, as Acrobat, Preview and browsers do (#5141). With nothing selected, the bar opens as
    /// it was: with the last search.
    pub fn open_find_for_selection(&mut self) {
        // The search runs on each page alone, so a selection across pages is no phrase to find:
        // the bar opens with the last search, as for Select All.
        let selection = self.session.text.selection.filter(|s| !self.session.all_text && s.pages().start() == s.pages().end());
        let phrase = selection.and_then(|_| self.selected_text().as_deref().and_then(find_phrase));
        // The page of the selection, which in a two-page view or a scroll that shows two is not
        // always the one the view counts as current.
        let anchor = selection.map_or_else(|| self.current(), |s| s.page);
        // The glyphs of the selection on its page, to start from the match that covers them.
        let glyphs = selection.and_then(|s| s.glyphs_on(s.page, self.doc_texts().page(s.page)?));
        self.open_find();
        if let (Some(phrase), Some(selection), Some(f)) = (phrase, selection, self.find.as_mut()) {
            // A selection already taken as the search is not taken again until it changes: what
            // was typed since stays.
            if f.taken == Some(selection) {
                return;
            }
            f.taken = Some(selection);
            // The same search again keeps its matches and the match the reader is on.
            if f.query != phrase || f.case_query != phrase {
                f.query = phrase;
                // A new search starts from the page of the selection: an earlier one that
                // followed its matches here must not pull this one back to the page it began on.
                f.matches = FindMatches::new(anchor);
                self.rerun_find_covering(glyphs.map(|g| (anchor, g)));
            }
        }
    }

    /// Re-run the search on all pages whose text is known (after the query changed).
    pub fn rerun_find(&mut self) {
        self.rerun_find_covering(None);
    }

    /// [`Self::rerun_find`], with the match that covers `selected` (a page and its glyphs) the
    /// current one when there is one, so a word that also occurs earlier on the page keeps the
    /// reader where the selection is.
    fn rerun_find_covering(&mut self, selected: Option<(usize, Range<usize>)>) {
        let current = self.view.current;
        let reveal_page = {
            let DocView { find, session, search_coord, .. } = self;
            let Some(f) = find.as_mut() else { return };
            f.case_query = f.query.clone();
            // Refining the query keeps the page the reader started searching from, even when an
            // automatic choice has already scrolled them to a match.
            let from = f.matches.from().unwrap_or(current);
            f.matches = FindMatches::new(from);
            f.pending_flash = None;
            f.matches_gen = f.matches_gen.wrapping_add(1);
            f.search_epoch = f.search_epoch.wrapping_add(1);
            if f.case_query.trim().is_empty() {
                search_coord.cancel();
                return;
            }
            let mut pages: Vec<usize> = session.texts.keys().copied().collect();
            pages.sort_unstable();
            let mut updates = Vec::new();
            for &p in &pages {
                if let Some(text) = session.texts.get(&p) {
                    search_coord.insert_from_page_text(p, text);
                    let found = text.find_opts(&f.case_query, f.options.match_case, f.options.whole_word);
                    if !found.is_empty() {
                        updates.push((p, found));
                    }
                }
            }
            let mut reveal = !updates.is_empty() && f.matches.set_pages_batch(updates);
            if let Some(index) = search_coord.index() {
                reveal |= scan_small_index(f, index, &session.texts);
            }
            let covering = selected.and_then(|(page, glyphs)| {
                let page_matches = f.matches.page_matches(page);
                let local = page_matches.iter().position(|m| m.range.start < glyphs.end && glyphs.start < m.range.end)?;
                let before: usize = f.matches.pages_with_matches().take_while(|&(p, _)| p < page).map(|(_, ms)| ms.len()).sum();
                Some(before + local)
            });
            if let Some(i) = covering.filter(|&i| f.matches.current() != Some(i)) {
                f.matches.pick(i);
                reveal = true;
            }
            f.matches.current_match().map(|m| m.page).filter(|_| reveal)
        };
        if let Some(p) = reveal_page {
            self.flash_match(p);
        }
    }

    pub(super) fn refresh_find_page(&mut self, page: usize) {
        if let Some(text) = self.session.texts.get(&page) {
            self.search_coord.insert_from_page_text(page, text);
        }
        let target = {
            let (Some(f), Some(text)) = (self.find.as_mut(), self.session.texts.get(&page)) else { return };
            if f.case_query.trim().is_empty() {
                return;
            }
            let found = text.find_opts(&f.case_query, f.options.match_case, f.options.whole_word);
            let mut reveal = false;
            if !page_matches_equal(&f.matches, page, &found) {
                reveal = f.matches.set_page(page, found);
                f.matches_gen = f.matches_gen.wrapping_add(1);
            }
            if f.pending_flash == Some(page) && f.matches.current_match().is_some_and(|m| m.page == page) {
                f.pending_flash = None;
                Some(page)
            } else {
                f.matches.current_match().map(|m| m.page).filter(|_| reveal)
            }
        };
        if let Some(p) = target {
            self.flash_match(p);
        }
    }

    /// Seeds the compact [`super::search_coord::SearchIndex`] from any resident `PageText`s.
    pub(crate) fn seed_search_index_from_texts(&self) {
        for (&page, text) in &self.session.texts {
            self.search_coord.insert_from_page_text(page, text);
        }
    }

    /// Pages searched so far for the Find bar and Search panel progress display.
    pub(crate) fn search_progress(&self) -> usize {
        if self.search_coord.has_search() { self.search_coord.searched_pages() } else { self.session.texts.len() + self.session.text_failed.len() }
    }

    /// Reconciles the view's `Find` state with [`Self::search_coord`], syncing index invalidation,
    /// starting or cancelling off-thread search workers, and draining arrived match batches.
    pub(crate) fn sync_search(&mut self, session: &pdfcraft_engine::Session, ctx: &egui::Context, run_inline: bool) {
        if self.find.is_none() {
            if self.search_coord.is_active() || self.search_coord.index().is_some() {
                self.search_coord.invalidate_all();
                self.search_cache = None;
            }
            return;
        }
        if self.find.as_ref().and_then(|f| f.pending_flash).is_some_and(|p| self.session.text_failed.contains(&p))
            && let Some(f) = self.find.as_mut()
        {
            f.pending_flash = None;
        }
        let Some(doc) = session.get(self.id) else { return };
        let parsed = if doc.uses_layered_comments() { doc.base_parsed().clone() } else { doc.parsed() };
        let config = session.render_config(self.id).unwrap_or_default();
        let sync = self.search_coord.sync_document(doc, &parsed, &config, self.revisions.base_of(0).0);
        self.apply_search_sync(sync);
        self.seed_search_index_from_texts();

        let Some((query, case_sensitive, whole_words, epoch, start_page)) = self.find.as_ref().map(|f| {
            let start = f.matches.from().or_else(|| f.matches.current_match().map(|m| m.page)).unwrap_or(self.view.current);
            (f.case_query.clone(), f.options.match_case, f.options.whole_word, f.search_epoch, start)
        }) else {
            return;
        };
        if query.trim().is_empty() {
            self.search_coord.cancel();
            return;
        }
        if self.search_coord.needs_start(epoch, &query, case_sensitive, whole_words) {
            let wake_ctx = ctx.clone();
            let wake = Wake::new(move || wake_ctx.request_repaint());
            self.search_coord.start_search(SearchParams {
                parsed,
                config,
                runtime: session.render_runtime(),
                page_count: self.page_count,
                start_page,
                query,
                case_sensitive,
                whole_words,
                epoch,
                run_inline,
                wake,
            });
        }
        let batches = self.search_coord.poll();
        if !batches.is_empty() {
            self.apply_search_batches(batches);
        }
        if self.search_coord.has_more_queued() {
            ctx.request_repaint();
        }
    }

    fn apply_search_sync(&mut self, sync: SyncOutcome) {
        let current = self.view.current;
        let Some(f) = self.find.as_mut() else { return };
        match sync {
            SyncOutcome::Clean => {}
            SyncOutcome::InvalidatedAll => {
                f.matches = FindMatches::new(current);
                f.pending_flash = None;
                f.matches_gen = f.matches_gen.wrapping_add(1);
                f.search_epoch = f.search_epoch.wrapping_add(1);
            }
            SyncOutcome::InvalidatedPages(pages) => {
                let clears: Vec<(usize, Vec<Range<usize>>)> =
                    pages.into_iter().filter(|&page| !page_matches_equal(&f.matches, page, &[])).map(|page| (page, Vec::new())).collect();
                if !clears.is_empty() {
                    f.matches.set_pages_batch(clears);
                    f.matches_gen = f.matches_gen.wrapping_add(1);
                }
                f.search_epoch = f.search_epoch.wrapping_add(1);
            }
        }
    }

    fn apply_search_batches(&mut self, batches: Vec<SearchBatch>) {
        let mut reveal = false;
        {
            let Some(f) = self.find.as_mut() else { return };
            if f.case_query.trim().is_empty() {
                return;
            }
            let multi = batches.len() > 1;
            let mut touched = HashSet::new();
            let mut updates = Vec::new();
            for batch in batches {
                for (page, ranges, truncated) in batch.pages {
                    if truncated {
                        self.reports.cut(page);
                    }
                    if !page_matches_equal(&f.matches, page, &ranges) || (multi && touched.contains(&page)) {
                        if multi {
                            touched.insert(page);
                        }
                        updates.push((page, ranges));
                    }
                }
            }
            if !updates.is_empty() {
                reveal = f.matches.set_pages_batch(updates);
                f.matches_gen = f.matches_gen.wrapping_add(1);
            }
        }
        if reveal && let Some(p) = self.find.as_ref().and_then(|f| f.matches.current_match()).map(|m| m.page) {
            self.flash_match(p);
        }
    }

    /// Go to match `i` (the Search panel's results).
    pub fn go_to_match(&mut self, i: usize) {
        let Some(f) = self.find.as_mut() else { return };
        if i >= f.matches.len() {
            return;
        }
        f.matches.pick(i);
        self.show_current_match();
    }

    /// Move to the next/previous match.
    pub fn find_step(&mut self, forward: bool) {
        let Some(f) = self.find.as_mut() else { return };
        if f.matches.step(!forward).is_none() {
            return;
        }
        self.show_current_match();
    }

    /// Show the current match, which the matches already chose (the find bar and the Search panel
    /// step or pick it). Only explicit search navigation joins history; background refresh uses
    /// `flash_match` alone.
    pub(super) fn show_current_match(&mut self) {
        let Some(p) = self.find.as_ref().and_then(|f| f.matches.current_match()).map(|m| m.page) else { return };
        self.go_to_page(p);
        self.flash_match(p);
    }

    /// Bounding horizontal span `(mx0, mx1)`, displayed page width `dw`, and centre of the current
    /// match in page points on its displayed page (from the top-left corner, after view rotation),
    /// where the page view's go-to point takes it.
    fn match_display_bounds(&self) -> Option<(f64, f64, f64, Point)> {
        let m = self.find.as_ref()?.matches.current_match()?;
        let glyphs = self.session.texts.get(&m.page)?.glyphs.get(m.range.clone())?;
        let [x0, y0, x1, y1] = glyphs.iter().map(|g| g.rect).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
        let &(w, h) = self.page_sizes.get(m.page).filter(|(w, h)| *w > 0.0 && *h > 0.0)?;
        let (w, h) = (f64::from(w), f64::from(h));
        let (x0, y0, x1, y1) = (f64::from(x0).clamp(0.0, w), f64::from(y0).clamp(0.0, h), f64::from(x1).clamp(0.0, w), f64::from(y1).clamp(0.0, h));
        let cx = ((x0 + x1) / 2.0).clamp(0.0, w);
        let cy = ((y0 + y1) / 2.0).clamp(0.0, h);
        // Turned clockwise by the view rotation.
        Some(match self.view.rotation % 360 {
            90 => ((h - y1).min(h - y0), (h - y1).max(h - y0), h, Point::new(h - cy, cx)),
            180 => ((w - x1).min(w - x0), (w - x1).max(w - x0), w, Point::new(w - cx, h - cy)),
            270 => (y0.min(y1), y0.max(y1), h, Point::new(cy, w - cx)),
            _ => (x0.min(x1), x0.max(x1), w, Point::new(cx, cy)),
        })
    }

    /// Whether a match spanning `[mx0, mx1]` on a displayed page of width `dw` already sits inside
    /// the horizontal viewport at the reader's current horizontal scroll offset.
    fn match_horizontally_visible(&self, page: usize, mx0: f64, mx1: f64, dw: f64) -> bool {
        let vp = self.viewport_rect();
        if !vp.is_positive() || !dw.is_finite() || dw <= 0.0 {
            return false;
        }
        let rot = self.view.rotation % 360;
        let (page_left, scale) = if let Some(rect) = self.page_screen_rect(page).filter(|r| r.width() > 0.0) {
            (f64::from(rect.left()), f64::from(rect.width()) / dw)
        } else if self.view.display == craft::pages::PageDisplay::Single
            && let Some(placed) = self.session.placed.first().filter(|p| p.rect.width() > 0.0)
            && let Some(&(pw, ph)) = self.page_sizes.get(placed.page).filter(|(w, h)| *w > 0.0 && *h > 0.0)
        {
            let ref_dw = if rot == 90 || rot == 270 { f64::from(ph) } else { f64::from(pw) };
            let scale = f64::from(placed.rect.width()) / ref_dw;
            (f64::from(placed.rect.center().x) - dw * scale * 0.5, scale)
        } else {
            return false;
        };
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }
        let scx = page_left + 0.5 * (mx0 + mx1) * scale;
        let vp_l = f64::from(vp.left());
        let vp_r = f64::from(vp.right());
        let margin = 8.0_f64.min((vp_r - vp_l) * 0.25);
        scx >= vp_l + margin && scx <= vp_r - margin
    }

    fn flash_match(&mut self, page: usize) {
        // Put the match's centre at the window's centre, as Acrobat does (#3530) and as a /FitR
        // destination's rectangle is: a page wider or taller than the window no longer leaves it
        // off to one side or near an edge. When `keep_horizontal_on_search` is enabled and the
        // match is already horizontally visible inside the viewport, keep the reader's horizontal
        // scroll offset steady so centred pages do not jitter left and right across Next/Previous.
        // Finite only: a hostile page's glyphs can span -inf..inf, and NaN survives `clamp`.
        if let Some((mx0, mx1, dw, mut centre)) =
            self.match_display_bounds().filter(|(mx0, mx1, _, c)| mx0.is_finite() && mx1.is_finite() && c.x.is_finite() && c.y.is_finite())
        {
            if let Some(f) = self.find.as_mut() {
                f.pending_flash = None;
            }
            if self.keep_horizontal_on_search && self.match_horizontally_visible(page, mx0, mx1, dw) {
                centre.x = f64::NAN;
            }
            self.view.go_to_point(page, centre, (0.5, 0.5));
        } else {
            // The match line's top, centred on that axis alone (a NaN axis keeps its offset).
            let has_text = self.session.texts.contains_key(&page);
            let top = self
                .find
                .as_ref()
                .and_then(|f| f.matches.current_match())
                .and_then(|m| self.session.texts.get(&m.page).and_then(|t| t.glyphs.get(m.range.start)))
                .map(|g| f64::from(g.rect[1]))
                .zip(self.page_sizes.get(page).map(|&(_, h)| f64::from(h)))
                .filter(|(y, h)| y.is_finite() && h.is_finite() && *h > 0.0);
            if let Some(f) = self.find.as_mut() {
                f.pending_flash = (!has_text && !self.session.text_failed.contains(&page)).then_some(page);
            }
            match top {
                Some((y, h)) => self.view.go_to_point(page, Point::new(f64::NAN, y.clamp(0.0, h)), (0.5, 0.5)),
                None => self.view.go_to(page),
            }
        }
    }

    /// Ends automatic search following after the reader navigated or scrolled the view. A
    /// programmatic search flash never comes through here, so that its own scroll cannot be
    /// mistaken for the reader's.
    pub(super) fn end_find_following(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.matches.stop_following();
            f.pending_flash = None;
        }
    }
}

/// The find bar at the page view's top edge, end-aligned. In Edit text mode (`editing`) it offers a
/// Replace row: Replace changes the highlighted match, Replace all every match, each inside its own
/// paragraph.
pub(super) fn find_bar(view: &mut DocView, pages: usize, area: Rect, editing: bool, ui: &mut egui::Ui) {
    let searched = view.search_progress();
    let key = view.pane.key;
    let Some(find) = view.find.as_mut() else { return };
    // The Search panel shows this search.
    if find.in_panel {
        find.bar_rect = None;
        return;
    }
    // The query field clears itself on the first Escape and only passes the next one on. Esc
    // takes the reader back to reading in one press, as in 0.22.0 (#9254), so an Escape that
    // emptied a typed query closes the bar in the same pass.
    let had_query = !find.query.is_empty();
    let escape = escape_in_frame(ui.ctx());
    // One id per pane, so two panes' bars do not share a field id (and so the focus).
    let shown = ui
        .push_id(("find-bar", key), |ui| {
            TaskBar::at_edge(tl!("Find"), Align::End).show(ui, area.shrink2(egui::vec2(6.0, 12.0)), |ui, _cx| {
                let Find { query, options, matches, bar, replacement, replacing, .. } = &mut *find;
                let mut find_bar = FindBar::new(query, options, matches).state(bar).progress(searched, pages);
                if editing {
                    find_bar = find_bar.replace(replacement, replacing);
                }
                find_bar.show(ui)
            })
        })
        .inner;
    find.bar_rect = Some(shown.response.rect);
    find.bar_pass = ui.ctx().cumulative_pass_nr();
    let Some(out) = shown.inner else { return };
    let cleared_by_escape = escape && had_query && view.find.as_ref().is_some_and(|f| f.query.is_empty());
    if out.closed || cleared_by_escape {
        view.find = None;
        view.search_coord.invalidate_all();
        view.search_cache = None;
        return;
    }
    match out.request {
        Some(FindRequest::Replace { .. }) => view.pending_action = Some(ViewAction::Replace { all: false }),
        Some(FindRequest::ReplaceAll { .. }) => view.pending_action = Some(ViewAction::Replace { all: true }),
        _ => {}
    }
    if out.search {
        view.rerun_find();
    }
    if out.stepped {
        // The bar already stepped the matches.
        view.show_current_match();
    }
}
