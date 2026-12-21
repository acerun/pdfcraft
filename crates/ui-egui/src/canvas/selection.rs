use super::{Arc, DocInfo, DocView, Edit, PageGeometry, PageSession, PageText, Pos2, Range, Rect, comments};
use crate::QuickTool;
use craft::behavior::kurbo::{self, Point};
use craft::behavior::{IconId, Selection};
use craft::pages::ui::{PageBody, PageTextSource, PageTexts, TextSelection, TextSpan as FwSpan};
use craft::ui::buttons::IconButton;
use craft::ui::canvas_controls::TaskBar;
use craft::ui::contract::{Props as _, Show as _};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};

/// The text layer of a page that could not be read: a page with nothing to select, which a selection across
/// pages passes over.
static NO_TEXT: PageText = PageText::empty();

/// Cache key for [`AppText::rows_between`] (`PageText::visual_between`), preventing repeated table/column
/// row heuristics every frame while a selection sits stationary.
#[derive(Clone, Copy, PartialEq, Eq)]
struct VisualBetweenKey {
    text_ptr: usize,
    glyphs_ptr: usize,
    glyphs_len: usize,
    line_of_ptr: usize,
    line_of_len: usize,
    anchor: usize,
    head: usize,
    x_bits: u32,
    bottom_bits: u32,
    anchor_rect: Option<[u32; 4]>,
    head_rect: Option<[u32; 4]>,
}

const VISUAL_BETWEEN_CACHE_CAP: usize = 4;

struct VisualBetweenCache {
    entries: Vec<(VisualBetweenKey, Option<Vec<usize>>)>,
}

impl VisualBetweenCache {
    fn get(&self, key: &VisualBetweenKey) -> Option<&Option<Vec<usize>>> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn insert(&mut self, key: VisualBetweenKey, value: Option<Vec<usize>>) {
        if let Some((_, slot)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            *slot = value;
            return;
        }
        if self.entries.len() >= VISUAL_BETWEEN_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((key, value));
    }
}

thread_local! {
    static VISUAL_BETWEEN_CACHE: RefCell<VisualBetweenCache> = const { RefCell::new(VisualBetweenCache { entries: Vec::new() }) };
}

/// One page's extracted text as the framework's selection tool reads it. The tool works in the page as shown (the view
/// rotation applied, `PlacedPage::to_page`); the text layer is in view space, which the rotation leaves unturned, so
/// points and rectangles are mapped between the two here, along with `f32` to `f64`.
pub(crate) struct AppText<'a> {
    text: &'a PageText,
    /// The view rotation in degrees, 0 to 359.
    rotation: i32,
    /// The page's size in view space.
    size: (f64, f64),
    bottom: f32,
}

/// The cutoff in native page view space. Turning the view keeps the same document footer.
pub(crate) fn selection_bottom(height: f32, percent: u8) -> f32 {
    if percent == 0 || height <= 0.0 { f32::INFINITY } else { height * f32::from(100u8.saturating_sub(percent)) / 100.0 }
}

impl<'a> AppText<'a> {
    /// The layer `text` of a page `size` points large in view space, shown turned by `rotation` degrees.
    pub(crate) fn new(text: &'a PageText, rotation: i32, size: (f32, f32), footer_percent: u8) -> Self {
        Self {
            text,
            bottom: selection_bottom(size.1, footer_percent),
            rotation: rotation.rem_euclid(360),
            size: (f64::from(size.0), f64::from(size.1)),
        }
    }

    fn keep(&self, mut glyphs: Vec<usize>) -> Vec<usize> {
        if self.bottom.is_finite() {
            glyphs.retain(|&i| self.text.glyphs.get(i).is_some_and(|g| g.above(self.bottom)));
        }
        glyphs
    }

    /// A point of the page as shown, in view space.
    fn to_view(&self, p: Point) -> (f32, f32) {
        let (w, h) = self.size;
        let (x, y) = match self.rotation {
            90 => (p.y, h - p.x),
            180 => (w - p.x, h - p.y),
            270 => (w - p.y, p.x),
            _ => (p.x, p.y),
        };
        (x as f32, y as f32)
    }

    /// A point of view space, in the page as shown.
    fn to_shown(&self, x: f32, y: f32) -> Point {
        let (w, h) = self.size;
        let (x, y) = (f64::from(x), f64::from(y));
        match self.rotation {
            90 => Point::new(h - y, x),
            180 => Point::new(w - x, h - y),
            270 => Point::new(y, w - x),
            _ => Point::new(x, y),
        }
    }

    fn shown_rect(&self, r: [f32; 4]) -> kurbo::Rect {
        kurbo::Rect::from_points(self.to_shown(r[0], r[1]), self.to_shown(r[2], r[3]))
    }

    /// A rectangle of the page as shown, in view space as `[x0, y0, x1, y1]`.
    pub(crate) fn view_rect(&self, r: kurbo::Rect) -> [f32; 4] {
        let (a, b) = (self.to_view(Point::new(r.x0, r.y0)), self.to_view(Point::new(r.x1, r.y1)));
        [a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)]
    }

    fn rows_end_x(&self, end_x: f64) -> Option<f32> {
        match self.rotation {
            0 => Some(end_x as f32),
            180 => Some((self.size.0 - end_x) as f32),
            _ => None,
        }
    }

    fn visual_between_key(&self, anchor: usize, head: usize, x_f32: f32) -> VisualBetweenKey {
        VisualBetweenKey {
            text_ptr: std::ptr::from_ref(self.text).addr(),
            glyphs_ptr: self.text.glyphs.as_ptr().addr(),
            glyphs_len: self.text.glyphs.len(),
            line_of_ptr: self.text.line_of.as_ptr().addr(),
            line_of_len: self.text.line_of.len(),
            anchor,
            head,
            x_bits: x_f32.to_bits(),
            bottom_bits: self.bottom.to_bits(),
            anchor_rect: self.text.glyphs.get(anchor).map(|g| g.rect.map(f32::to_bits)),
            head_rect: self.text.glyphs.get(head).map(|g| g.rect.map(f32::to_bits)),
        }
    }

    /// Runs `f` on the cached [`PageText::visual_between`] glyphs (filtered by the footer margin)
    /// without cloning the glyph vector when callers only inspect it.
    fn with_rows_between<R>(&self, anchor: usize, head: usize, end_x: f64, f: impl FnOnce(&[usize]) -> R) -> Option<R> {
        let x_f32 = self.rows_end_x(end_x)?;
        let key = self.visual_between_key(anchor, head, x_f32);
        let mut f = Some(f);
        let hit = VISUAL_BETWEEN_CACHE.with(|cache| {
            let guard = cache.try_borrow().ok()?;
            let entry = guard.get(&key)?;
            Some(entry.as_deref().and_then(|rows| f.take().map(|func| func(rows))))
        });
        if let Some(result) = hit {
            return result;
        }
        let computed = self.text.visual_between(anchor, head, Some(x_f32)).map(|glyphs| self.keep(glyphs));
        let out = computed.as_deref().and_then(|rows| f.take().map(|func| func(rows)));
        VISUAL_BETWEEN_CACHE.with(|cache| {
            if let Ok(mut guard) = cache.try_borrow_mut() {
                guard.insert(key, computed);
            }
        });
        out
    }

    fn rows_between_has_text(&self, anchor: usize, head: usize, end_x: f64) -> Option<bool> {
        self.with_rows_between(anchor, head, end_x, |rows| has_glyph_list_text(self.text, rows))
    }

    /// Whether page-space point `p` lies over a glyph or a normal inter-word space on a text line.
    pub(crate) fn has_text_at(&self, p: Point) -> bool {
        let (x, y) = self.to_view(p);
        self.text.has_text_at_above(x, y, self.bottom)
    }
}

impl PageTextSource for AppText<'_> {
    fn glyph_count(&self) -> usize {
        self.text.glyphs.len()
    }

    fn glyph_at(&self, p: Point) -> Option<usize> {
        let (x, y) = self.to_view(p);
        self.text.nearest_above(x, y, self.bottom)
    }

    fn glyph_box_at(&self, p: Point) -> Option<usize> {
        let (x, y) = self.to_view(p);
        self.text.glyph_at_above(x, y, self.bottom)
    }

    fn line_rects(&self, glyphs: Range<usize>) -> Vec<kurbo::Rect> {
        self.text.line_rects_above(glyphs, self.bottom).into_iter().map(|r| self.shown_rect(r)).collect()
    }

    fn glyphs_in(&self, rect: kurbo::Rect) -> Vec<usize> {
        self.keep(self.text.glyphs_in(self.view_rect(rect)))
    }

    fn word_at(&self, glyph: usize) -> Option<Range<usize>> {
        self.text.word_at(glyph).map(|(first, last)| first..last.saturating_add(1))
    }

    fn line_at(&self, glyph: usize) -> Option<Range<usize>> {
        self.text.line_at(glyph).map(|(first, last)| first..last.saturating_add(1))
    }

    fn text_of(&self, glyphs: Range<usize>) -> String {
        self.text.text_above(glyphs, self.bottom)
    }

    fn column_text(&self, glyphs: &[usize]) -> String {
        if self.bottom.is_infinite() { self.text.column_text(glyphs) } else { self.text.column_text(&self.keep(glyphs.to_vec())) }
    }

    /// What a drag over table rows selects by rows, not reading order's detour down each column. Rows run along the
    /// text layer's x axis, which a quarter turn of the view makes the shown y axis: only an unturned or half-turned
    /// page has an `end_x` to take.
    fn rows_between(&self, anchor: usize, head: usize, end_x: f64) -> Option<Vec<usize>> {
        self.with_rows_between(anchor, head, end_x, <[usize]>::to_vec)
    }
}

/// How many distinct pages [`DocTexts`] caches inline on the stack before spilling to its two-level
/// overflow block table. Covers normal passes (visible pages + selection) with zero heap allocations.
const INLINE_DOC_TEXT_SLOTS: usize = 8;

/// Pages per heap block in [`DocTexts`]'s overflow table when a single pass queries more than
/// [`INLINE_DOC_TEXT_SLOTS`] distinct pages (e.g. a wide multi-page selection).
const OVERFLOW_BLOCK_SIZE: usize = 64;

#[derive(Clone, Copy)]
enum PageSizes<'a> {
    Pairs(&'a [(f32, f32)]),
    Info(&'a [pdfcraft_render::PageInfo]),
}

impl PageSizes<'_> {
    fn get(&self, page: usize) -> (f32, f32) {
        match *self {
            Self::Pairs(sizes) => sizes.get(page).copied().unwrap_or_default(),
            Self::Info(pages) => pages.get(page).map_or((0.0, 0.0), |p| (p.width, p.height)),
        }
    }

    fn len(&self) -> usize {
        match *self {
            Self::Pairs(sizes) => sizes.len(),
            Self::Info(pages) => pages.len(),
        }
    }
}

struct OverflowChunk<'a> {
    slots: [OnceCell<(usize, AppText<'a>)>; INLINE_DOC_TEXT_SLOTS],
    next: OnceCell<Box<OverflowChunk<'a>>>,
}

impl<'a> OverflowChunk<'a> {
    fn new() -> Self {
        Self { slots: [const { OnceCell::new() }; INLINE_DOC_TEXT_SLOTS], next: OnceCell::new() }
    }

    fn get_or_insert(&self, page: usize, text: &'a PageText, rotation: i32, size: (f32, f32), footer_percent: u8) -> &AppText<'a> {
        let mut chunk = self;
        loop {
            for slot in &chunk.slots {
                if let Some((p, app)) = slot.get() {
                    if *p == page {
                        return app;
                    }
                } else {
                    let (_, app) = slot.get_or_init(|| (page, AppText::new(text, rotation, size, footer_percent)));
                    return app;
                }
            }
            chunk = chunk.next.get_or_init(|| Box::new(OverflowChunk::new()));
        }
    }
}

type OverflowBlock<'a> = Box<[OnceCell<AppText<'a>>]>;

/// The text layers of a document's pages for the selection tool, built lazily per queried page from
/// what the view has read without copying or scanning the session's cached text map.
pub(crate) struct DocTexts<'a> {
    texts: &'a HashMap<usize, Arc<PageText>>,
    failed: &'a HashSet<usize>,
    rotation: i32,
    sizes: PageSizes<'a>,
    footer_percent: u8,
    inline: [OnceCell<(usize, AppText<'a>)>; INLINE_DOC_TEXT_SLOTS],
    blocks: OnceCell<Vec<OnceCell<OverflowBlock<'a>>>>,
    tail: OnceCell<Box<OverflowChunk<'a>>>,
}

impl<'a> DocTexts<'a> {
    fn with_sizes(
        texts: &'a HashMap<usize, Arc<PageText>>,
        failed: &'a HashSet<usize>,
        rotation: i32,
        sizes: PageSizes<'a>,
        footer_percent: u8,
    ) -> Self {
        Self {
            texts,
            failed,
            rotation,
            sizes,
            footer_percent,
            inline: [const { OnceCell::new() }; INLINE_DOC_TEXT_SLOTS],
            blocks: OnceCell::new(),
            tail: OnceCell::new(),
        }
    }

    /// The layers in `texts`, shown turned by `rotation`, with `sizes` the pages' sizes in view space. A page in
    /// `failed` has an empty layer: nothing is selected on it, and it does not hold a copy back.
    // PLAN: the decisions give `new(texts, rotation, sizes)`; `failed` is added so failed pages stay out of a copy.
    pub(crate) fn new(
        texts: &'a HashMap<usize, Arc<PageText>>,
        failed: &'a HashSet<usize>,
        rotation: impl Into<i32>,
        sizes: &'a [(f32, f32)],
        footer_percent: u8,
    ) -> Self {
        Self::with_sizes(texts, failed, rotation.into(), PageSizes::Pairs(sizes), footer_percent)
    }

    /// Like [`Self::new`], reading page dimensions directly from `info.pages` without allocating a
    /// temporary `Vec<(f32, f32)>`.
    pub(crate) fn from_info(
        texts: &'a HashMap<usize, Arc<PageText>>,
        failed: &'a HashSet<usize>,
        rotation: impl Into<i32>,
        info: &'a DocInfo,
        footer_percent: u8,
    ) -> Self {
        Self::with_sizes(texts, failed, rotation.into(), PageSizes::Info(&info.pages), footer_percent)
    }

    fn raw_text(&self, page: usize) -> Option<&'a PageText> {
        if let Some(t) = self.texts.get(&page) {
            Some(t.as_ref())
        } else if self.failed.contains(&page) {
            Some(&NO_TEXT)
        } else {
            None
        }
    }

    fn build_app(&self, page: usize, text: &'a PageText) -> AppText<'a> {
        AppText::new(text, self.rotation, self.sizes.get(page), self.footer_percent)
    }

    /// Page `page`'s layer, with its mappings to view space.
    pub(crate) fn app(&self, page: usize) -> Option<&AppText<'a>> {
        let text = self.raw_text(page)?;
        for slot in &self.inline {
            if let Some((p, app)) = slot.get() {
                if *p == page {
                    return Some(app);
                }
            } else {
                let (_, app) = slot.get_or_init(|| (page, self.build_app(page, text)));
                return Some(app);
            }
        }
        Some(self.app_overflow(page, text))
    }

    fn app_overflow(&self, page: usize, text: &'a PageText) -> &AppText<'a> {
        let limit = self.sizes.len();
        if page < limit {
            let blocks = self.blocks.get_or_init(|| (0..limit.div_ceil(OVERFLOW_BLOCK_SIZE)).map(|_| OnceCell::new()).collect());
            if let Some(block_cell) = blocks.get(page / OVERFLOW_BLOCK_SIZE) {
                let block = block_cell.get_or_init(|| (0..OVERFLOW_BLOCK_SIZE).map(|_| OnceCell::new()).collect::<Vec<_>>().into_boxed_slice());
                if let Some(cell) = block.get(page % OVERFLOW_BLOCK_SIZE) {
                    return cell.get_or_init(|| self.build_app(page, text));
                }
            }
        }
        let tail = self.tail.get_or_init(|| Box::new(OverflowChunk::new()));
        tail.get_or_insert(page, text, self.rotation, self.sizes.get(page), self.footer_percent)
    }
}

impl PageTexts for DocTexts<'_> {
    fn page(&self, page: usize) -> Option<&dyn PageTextSource> {
        self.app(page).map(|t| t as &dyn PageTextSource)
    }
}

/// What [`DocView::tool_marks`] gives a marking tool.
#[derive(Debug, PartialEq)]
pub(crate) enum ToolMarks {
    /// Nothing to mark now (perhaps later, once the selection's pages are read).
    None,
    /// (page, quads) for each page the selection covers: mark them all, in one undo step. Then
    /// the page the selection ends on, where the drag finished ([`DocView::selection_marks_edit`]).
    Marks(Vec<(usize, Vec<[f64; 8]>)>, usize),
    /// The selection covers a page whose text could not be read: not marked, say why.
    Unreadable,
}

/// Reading-order text from glyph `start.1` on page `start.0` to glyph `end.1` on page `end.0`,
/// both included, `start` first: what a reading-order selection covers, which a copy reads off
/// the UI thread too ([`crate::DocumentCopyJob::of_selection`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSpan {
    pub(crate) start: (usize, usize),
    pub(crate) end: (usize, usize),
}

impl TextSpan {
    /// The glyphs covered on `page`, which has `len` glyphs: the rest of the first page, every
    /// page between whole, the last page up to its end glyph. `None` off its pages.
    pub(crate) fn on(&self, page: usize, len: usize) -> Option<Range<usize>> {
        if page < self.start.0 || page > self.end.0 {
            return None;
        }
        let from = if page == self.start.0 { self.start.1 } else { 0 };
        let to = if page == self.end.0 { self.end.1.saturating_add(1) } else { len };
        Some(from..to.max(from))
    }
}

/// A reading-order selection's ends in reading order; `None` for a column selection.
fn reading_span(selection: &TextSelection) -> Option<TextSpan> {
    let FwSpan::Run { anchor, head, head_page, .. } = selection.span else { return None };
    // (page, glyph) pairs compare in reading order.
    let (start, end) = if (selection.page, anchor) <= (head_page, head) {
        ((selection.page, anchor), (head_page, head))
    } else {
        ((head_page, head), (selection.page, anchor))
    };
    Some(TextSpan { start, end })
}

/// The page the selection ends on, where its drag finished: a reading-order selection's head page, a column
/// selection's own page.
fn head_page_of(selection: &TextSelection) -> usize {
    match selection.span {
        FwSpan::Run { head_page, .. } => head_page,
        _ => selection.page,
    }
}

/// O(1) check for whether `text.text_above(range, bottom)` would produce a non-empty string,
/// without allocating or concatenating the text.
fn has_text_above(text: &PageText, range: Range<usize>, bottom: f32) -> bool {
    let mut prev_line = None;
    for i in range {
        let Some(g) = text.glyphs.get(i) else { break };
        if !g.above(bottom) {
            continue;
        }
        if !g.text.is_empty() {
            return true;
        }
        let line = text.line_of.get(i).copied();
        if prev_line.is_some() && (prev_line != line || text.space_before.get(i).copied().unwrap_or(false)) {
            return true;
        }
        prev_line = line;
    }
    false
}

/// Checks whether `text.column_text(glyphs)` would produce a non-empty string, returning on the
/// first non-empty glyph without allocating a string.
fn has_glyph_list_text(text: &PageText, glyphs: &[usize]) -> bool {
    let mut valid = 0usize;
    for &i in glyphs {
        if let (Some(g), Some(_)) = (text.glyphs.get(i), text.line_of.get(i)) {
            if !g.text.is_empty() {
                return true;
            }
            valid += 1;
        }
    }
    valid > 1 && !text.column_text(glyphs).is_empty()
}

/// Whether `selection` covers only read pages and produces at least one character of text,
/// equivalent to `selection.text(texts).is_some_and(|t| !t.is_empty())` without allocating the
/// full selected string every frame.
fn selection_has_text(selection: &TextSelection, texts: &DocTexts<'_>) -> bool {
    if selection.pages().any(|p| texts.raw_text(p).is_none()) {
        return false;
    }
    match selection.span {
        FwSpan::Column { from, to, .. } => {
            let Some(app) = texts.app(selection.page) else { return false };
            let glyphs = app.glyphs_in(kurbo::Rect::from_points(from, to));
            has_glyph_list_text(app.text, &glyphs)
        }
        FwSpan::Run { anchor, head, head_page, end_x, .. } => {
            if selection.page == head_page
                && let Some(x) = end_x
                && let Some(app) = texts.app(selection.page)
                && let Some(has_rows_text) = app.rows_between_has_text(anchor, head, x)
            {
                return has_rows_text;
            }
            selection.pages().any(|page| {
                let Some(app) = texts.app(page) else { return false };
                selection.glyphs_on(page, app).is_some_and(|glyphs| has_text_above(app.text, glyphs, app.bottom))
            })
        }
        _ => selection.text(texts).is_some_and(|t| !t.is_empty()),
    }
}

// The selection's state lives in the page session, which the page body works on while the page view holds the view
// state; the view's methods below delegate to it.
impl PageSession {
    /// The text layers read so far, shown turned by `rotation`, with `sizes` the pages' sizes in view space.
    pub(crate) fn doc_texts<'a>(&'a self, rotation: u16, sizes: &'a [(f32, f32)]) -> DocTexts<'a> {
        DocTexts::new(&self.texts, &self.text_failed, rotation, sizes, self.selection_footer_percent)
    }

    /// The text layers read so far, shown turned by `rotation`, using page dimensions directly from `info.pages`.
    pub(crate) fn doc_texts_for_info<'a>(&'a self, rotation: u16, info: &'a DocInfo) -> DocTexts<'a> {
        DocTexts::from_info(&self.texts, &self.text_failed, rotation, info, self.selection_footer_percent)
    }

    /// The text selection as markup quadrilaterals in user space, one entry per page with
    /// selected text: (page, quads). Empty when there is nothing to mark yet.
    pub(crate) fn selection_quads(&self, info: &DocInfo, rotation: u16) -> Vec<(usize, Vec<[f64; 8]>)> {
        let Some(s) = self.text.selection else { return Vec::new() };
        if self.selection_unread() {
            return Vec::new();
        }
        let texts = self.doc_texts_for_info(rotation, info);
        s.pages()
            .filter_map(|p| {
                let page = info.pages.get(p)?;
                let app = texts.app(p)?;
                let quads: Vec<[f64; 8]> = s.rects_on(p, app).into_iter().map(|r| page.view_rect_to_quad(app.view_rect(r))).collect();
                (!quads.is_empty()).then_some((p, quads))
            })
            .collect()
    }

    /// Drops the selection, with the bar and the marks that waited on it.
    pub(crate) fn clear_selection(&mut self) {
        self.text.selection = None;
        self.actions_dismissed = None;
        self.marks_waiting = None;
    }

    /// Whether a page the selection covers is still to be read, so a selection is never copied or marked short.
    fn selection_unread(&self) -> bool {
        self.text.selection.is_some_and(|s| s.pages().any(|p| !self.texts.contains_key(&p) && !self.text_failed.contains(&p)))
    }

    /// Whether the selection covers a page whose text could not be read ([`DocView::selection_has_unreadable_page`]).
    fn selection_has_unreadable_page(&self) -> bool {
        self.text.selection.is_some_and(|s| s.pages().any(|p| self.text_failed.contains(&p)))
    }

    /// What a marking tool marks for the text selection, with the pages placed by `geo`
    /// ([`DocView::tool_marks`]).
    pub(crate) fn tool_marks(
        &mut self,
        tool: QuickTool,
        finished: bool,
        page: Option<usize>,
        whole: bool,
        info: &DocInfo,
        geo: PageGeometry<'_>,
    ) -> ToolMarks {
        let Some(sel) = self.text.selection else {
            self.marks_waiting = None;
            return ToolMarks::None;
        };
        if finished {
            self.marks_waiting = Some((tool, sel));
        }
        if !self.marks_waiting.as_ref().is_some_and(|(t, s)| *t == tool && *s == sel) {
            // The selection or the tool changed: the wait is over, so a drag passing back through
            // the selection it was for doesn't mark it before it is released.
            self.marks_waiting = None;
            return ToolMarks::None;
        }
        if whole && self.selection_has_unreadable_page() {
            self.marks_waiting = None;
            return ToolMarks::Unreadable;
        }
        if self.selection_unread() {
            return ToolMarks::None;
        }
        let marks = self.selection_quads(info, geo.rotation);
        if marks.is_empty() {
            // Every page is read and nothing is selected: nothing to wait for.
            self.marks_waiting = None;
            return ToolMarks::None;
        }
        if page.is_some_and(|page| !marks.iter().any(|(p, _)| *p == page)) {
            return ToolMarks::None;
        }
        self.marks_waiting = None;
        ToolMarks::Marks(marks, head_page_of(&sel))
    }

    /// The edit adding what a tool marks on a text selection ([`DocView::selection_marks_edit`]).
    pub(crate) fn selection_marks_edit(&mut self, edits: Vec<Edit>, head: usize) -> Option<Edit> {
        let edit = one_undo_step(edits);
        self.marks_across_pages = matches!(edit, Some(Edit::Batch { .. })).then_some(head);
        edit
    }
}

impl DocView {
    /// The text layers the view has read, for the selection tool and what reads its selection.
    pub(crate) fn doc_texts(&self) -> DocTexts<'_> {
        self.session.doc_texts(self.view.rotation, &self.page_sizes)
    }

    /// Whether a page the selection covers is still to be read, so a selection is never copied or marked short.
    fn selection_unread(&self) -> bool {
        self.session.selection_unread()
    }

    /// A reading-order selection whose pages are not all read yet: Copy reads them off the UI
    /// thread ([`crate::DocumentCopyJob::of_selection`]) rather than copying short or nothing.
    pub(crate) fn selection_waits_for_text(&self) -> Option<TextSpan> {
        let s = self.session.text.selection.filter(|_| self.selection_unread())?;
        reading_span(&s)
    }

    /// What a marking tool (a markup tool, Redact) marks for the text selection a drag, a
    /// multi-click or picking the tool just finished (`finished`): (page, quads) for every page
    /// the selection covers, as [`Self::selection_quads`], returned once: from one of its pages
    /// (`Some(page)`, called for each page drawn) or from anywhere (`None`). While a page it
    /// covers is still to be read, or none of its pages is drawn, nothing is marked yet: the
    /// selection is remembered with the tool and marked on a later frame, as long as neither has
    /// changed meanwhile. With `whole`, a selection over a page whose text could not be read is
    /// refused instead ([`Self::selection_has_unreadable_page`]).
    pub(crate) fn tool_marks(&mut self, tool: QuickTool, finished: bool, page: Option<usize>, whole: bool, info: &DocInfo) -> ToolMarks {
        let geo = PageGeometry { sizes: &self.page_sizes, rotation: self.view.rotation, viewport: self.viewport };
        self.session.tool_marks(tool, finished, page, whole, info, geo)
    }

    /// The edit adding what a tool marks on a text selection, one edit per page, as one undo
    /// step ([`one_undo_step`]). Across pages it is marked as such for `apply_edit`
    /// ([`Self::marks_across_pages`]), with `head`, the page the selection ends on, which it
    /// follows up as one markup: other batches of comments (Redact's page range or search) are
    /// not followed up.
    pub(crate) fn selection_marks_edit(&mut self, edits: Vec<Edit>, head: usize) -> Option<Edit> {
        self.session.selection_marks_edit(edits, head)
    }

    pub(crate) fn clear_selection(&mut self) {
        self.session.clear_selection();
    }

    /// The text selection as markup quadrilaterals in user space when all of it is on `page` and
    /// read, else `None`.
    pub(crate) fn selection_quads_on(&self, info: &DocInfo, page: usize) -> Option<Vec<[f64; 8]>> {
        let marks = self.session.selection_quads(info, self.view.rotation);
        let Ok([(p, quads)]) = <[_; 1]>::try_from(marks) else { return None };
        (p == page).then_some(quads)
    }

    /// Select text on `page` from glyph `from` to glyph `to` (tests and automation).
    pub fn select_text(&mut self, page: usize, from: usize, to: usize) {
        self.session.all_text = false;
        self.session.text.selection = Some(TextSelection::new(page, FwSpan::run(from, page, to)));
    }

    /// Screen position of the centre of glyph `glyph` on `page`, if that page is on screen and its
    /// text layer is loaded (used by UI tests and automation to aim pointer input).
    pub fn glyph_screen_pos(&self, page: usize, glyph: usize) -> Option<Pos2> {
        self.glyph_screen_rect(page, glyph).map(|r| r.center())
    }

    /// The screen rectangle of glyph `glyph` on `page`, when the page is on screen.
    pub fn glyph_screen_rect(&self, page: usize, glyph: usize) -> Option<Rect> {
        let xf = self.page_xform(page)?;
        let g = self.session.texts.get(&page)?.glyphs.get(glyph)?;
        Some(xf.view_rect(g.rect))
    }

    /// The selected text: of the pages read so far, after Select All of the document (Copy reads
    /// the others, [`DocView::pages_without_text`]). A selection across pages has each page's
    /// part on a line of its own, as Select All of the document does.
    pub fn selected_text(&self) -> Option<String> {
        if self.session.all_text {
            return Some(self.whole_text(&HashMap::new())).filter(|x| !x.is_empty());
        }
        self.session.text.selection?.text(&self.doc_texts()).filter(|x| !x.is_empty())
    }

    /// The selection's page, its text layer and the selected glyphs in copy order, for Copy with
    /// formatting. `None` after Select All of the document, for a column selection or a table's
    /// rows, which copy plain text (rows and tab-separated cells are not paragraphs), and for a
    /// selection across pages, whose formatted copy would hold one page of it: it copies plain
    /// text, every page's.
    pub(crate) fn selected_glyphs(&self) -> Option<(usize, Arc<PageText>, Vec<usize>)> {
        if self.session.all_text {
            return None;
        }
        let s = self.session.text.selection.filter(|s| s.pages().start() == s.pages().end())?;
        let t = self.session.texts.get(&s.page)?;
        let size = self.page_sizes.get(s.page).copied().unwrap_or_default();
        let source = AppText::new(t, self.view.rotation.into(), size, self.session.selection_footer_percent);
        let FwSpan::Run { anchor, head, end_x, .. } = s.span else { return None };
        // A table's rows, like a column, are tab-separated cells.
        if end_x.and_then(|x| source.with_rows_between(anchor, head, x, |_| ())).is_some() {
            return None;
        }
        let from = anchor.min(head);
        let to = anchor.max(head).saturating_add(1).min(t.glyphs.len());
        Some((s.page, t.clone(), source.keep((from..to).collect())))
    }

    /// Select every page without navigating; shared by Organize and the Pages sidebar.
    pub fn select_all_pages(&mut self) -> bool {
        let anchor = (self.page_count > 0).then_some(self.view.current);
        self.selected = Selection::new((0..self.page_count).collect(), anchor, anchor);
        !self.selected.items.is_empty()
    }

    /// Select all words on the current page, or every page in Organize.
    pub fn select_all(&mut self) -> bool {
        if self.organize {
            return self.select_all_pages();
        }
        // Scrolling continuously, Select All takes the whole document's text (#2639); one page at
        // a time, the page shown.
        // Like the page's, true once some text is selected: the pages whose text isn't read yet are
        // read when the selection is copied.
        if self.continuous() && self.page_count > 1 {
            self.session.text.selection = None;
            self.session.all_text = true;
            return self.has_any_read_text();
        }
        self.session.all_text = false;
        let page = self.view.current;
        let Some(t) = self.session.texts.get(&page) else { return false };
        let height = self.page_sizes.get(page).map_or(0.0, |s| s.1);
        let bottom = selection_bottom(height, self.session.selection_footer_percent);
        let mut eligible = t.glyphs.iter().enumerate().filter(|(_, g)| g.above(bottom));
        let Some((first, _)) = eligible.next() else {
            self.session.text.selection = None;
            return false;
        };
        let last = eligible.next_back().map_or(first, |(i, _)| i);
        self.session.text.selection = Some(TextSelection::new(page, FwSpan::run(first, page, last)));
        true
    }

    /// O(1)-fast-path check for whether any read page holds selectable text above the footer margin.
    fn has_any_read_text(&self) -> bool {
        (0..self.page_count).any(|p| {
            let Some(t) = self.session.texts.get(&p) else { return false };
            let height = self.page_sizes.get(p).map_or(0.0, |s| s.1);
            has_text_above(t, 0..t.glyphs.len(), selection_bottom(height, self.session.selection_footer_percent))
        })
    }

    /// Pages whose text [`DocView::whole_text`] still needs: not read yet, nor failed.
    pub(crate) fn pages_without_text(&self) -> Vec<usize> {
        (0..self.page_count).filter(|p| !self.session.texts.contains_key(p) && !self.session.text_failed.contains(p)).collect()
    }

    /// The whole document's text in page order, one page after another on new lines, from the
    /// pages' text read so far and `more` (pages read for this, keyed by page).
    pub(crate) fn whole_text(&self, more: &HashMap<usize, Arc<PageText>>) -> String {
        let mut out = String::new();
        for p in 0..self.page_count {
            let Some(t) = self.session.texts.get(&p).or_else(|| more.get(&p)) else { continue };
            let height = self.page_sizes.get(p).map_or(0.0, |s| s.1);
            let text = t.text_above(0..t.glyphs.len(), selection_bottom(height, self.session.selection_footer_percent));
            if text.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&text);
        }
        out
    }
}

#[derive(Clone, Copy)]
enum SelectionAction {
    Note,
    Markup(comments::CommentTool),
    Replace,
    Copy,
}

/// Edits that each add a page's part of something marked on a text selection, as one undo step:
/// the edit itself for one page, a batch named like it for several. For edits whose label has no
/// hole (adding a comment), so the batch's name is a wording the catalogues translate.
pub(crate) fn one_undo_step(mut edits: Vec<Edit>) -> Option<Edit> {
    if edits.len() <= 1 {
        return edits.pop();
    }
    let label = edits.first()?.label().wording.to_owned();
    Some(Edit::Batch { label, edits })
}

/// Where the selection bar goes: next to the selected text where the drag ended, which is on
/// screen, as a zero-width edge at the endpoint of the page rect as shown. Forward, the right
/// edge of the last rectangle on the head's page; backward (the head is earlier in reading order
/// than the anchor, on the same page or across pages), the left edge of the first one on the
/// head's page. Otherwise (a column, or nothing selected on the head's page) the right edge of
/// the last rectangle on the last page with text selected.
pub(super) fn bar_anchor(selection: &TextSelection, texts: &dyn PageTexts) -> Option<(usize, kurbo::Rect)> {
    let at_head = || {
        let FwSpan::Run { anchor, head, head_page, .. } = selection.span else { return None };
        let backward = (head_page, head) < (selection.page, anchor);
        let rects = selection.rects_on(head_page, texts.page(head_page)?);
        let rect = if backward { rects.first() } else { rects.last() }?;
        let x = if backward { rect.x0 } else { rect.x1 };
        Some((head_page, kurbo::Rect::new(x, rect.y0, x, rect.y1)))
    };
    at_head().or_else(|| {
        selection.pages().rev().find_map(|p| {
            let rects = selection.rects_on(p, texts.page(p)?);
            let rect = rects.last()?;
            Some((p, kurbo::Rect::new(rect.x1, rect.y0, rect.x1, rect.y1)))
        })
    })
}

/// Actions on an existing text selection, next to the selected words. Returns whether Copy was chosen; the caller
/// copies once the session borrow ends. It works on the page session, as the page body does, and takes the view's
/// `rotation` for where the words are shown.
// PLAN: pdf-canvas-w8's body calls `selection_bar(ui, body, session, info, prefs, may_mark, can_copy)`; `rotation`
// (`cx.rotation`) goes after `info`.
#[allow(clippy::too_many_arguments)]
pub(super) fn selection_bar(
    ui: &mut egui::Ui,
    body: &PageBody<'_>,
    session: &mut PageSession,
    info: &DocInfo,
    rotation: u16,
    prefs: &comments::CommentPrefs,
    can_comment: bool,
    can_copy: bool,
) -> bool {
    // An inline note draft may stay open after focus returns to the page.
    if body.pass.is_some_and(|p| p.press.phase.button_down()) || ui.ctx().text_edit_focused() || session.comments.composer.is_some() {
        return false;
    }
    let Some(selection) = session.text.selection else {
        session.actions_dismissed = None;
        return false;
    };
    if session.actions_dismissed == Some(selection) {
        return false;
    }
    let anchor = {
        let texts = session.doc_texts_for_info(rotation, info);
        if !selection_has_text(&selection, &texts) {
            return false;
        }
        let Some((page, last)) = bar_anchor(&selection, &texts) else { return false };
        let Some(placed) = body.pages.iter().find(|p| p.page == page) else { return false };
        let corners = [Point::new(last.x0, last.y0), Point::new(last.x1, last.y0), Point::new(last.x1, last.y1), Point::new(last.x0, last.y1)];
        let screen = corners.map(|c| placed.to_screen(c));
        if !body.rect.intersects(egui::Rect::from_points(&screen)) {
            return false;
        }
        screen.map(|p| body.view.to_doc(p)).to_vec()
    };
    // A comment or a replacement sits on one page: across pages, only markup and Copy.
    let across_pages = selection.pages().start() != selection.pages().end();
    let mut chosen = None;
    TaskBar::fixed(tl!("Selection"), &anchor).compact(true).show(ui, body.rect, |ui, _| {
        for (icon, label, action) in [
            (comments::CommentTool::Note.icon(), tl!("Add comment"), SelectionAction::Note),
            (comments::CommentTool::Highlight.icon(), tl!("Highlight"), SelectionAction::Markup(comments::CommentTool::Highlight)),
            (comments::CommentTool::Underline.icon(), tl!("Underline"), SelectionAction::Markup(comments::CommentTool::Underline)),
            (comments::CommentTool::StrikeOut.icon(), tl!("Strikethrough"), SelectionAction::Markup(comments::CommentTool::StrikeOut)),
            (comments::CommentTool::ReplaceText.icon(), tl!("Replace text"), SelectionAction::Replace),
        ] {
            let one_page_only = matches!(action, SelectionAction::Note | SelectionAction::Replace);
            let enabled = can_comment && !(across_pages && one_page_only);
            if IconButton::new(IconId::new(icon)).label(label).enabled(enabled).show(ui).clicked() {
                chosen = Some(action);
            }
        }
        if IconButton::new(IconId::new("copy")).label(tl!("Copy")).enabled(can_copy).show(ui).clicked() {
            chosen = Some(SelectionAction::Copy);
        }
    });
    let Some(action) = chosen else { return false };
    if let SelectionAction::Copy = action {
        // Copying closes the bar but keeps the words selected, for ⌘C or a second action.
        session.actions_dismissed = Some(selection);
        return true;
    }
    let marks = session.selection_quads(info, rotation);
    if marks.is_empty() {
        return false;
    }
    match action {
        SelectionAction::Note | SelectionAction::Replace => {
            // Disabled across pages (above).
            let Ok([(page, quads)]) = <[_; 1]>::try_from(marks) else { return false };
            let last = quads.last().copied().unwrap_or_default();
            let at = [last[2].max(last[6]), last[1].max(last[3])];
            session.clear_selection();
            let kind = if matches!(action, SelectionAction::Replace) {
                session.comments.replace = Some(quads);
                comments::ComposerKind::Replace
            } else {
                comments::ComposerKind::TextNote { quads }
            };
            session.comments.composer = Some(comments::Composer { page, at, kind, text: String::new(), focus: true });
        }
        SelectionAction::Markup(tool) => {
            // Every markup button carries a markup tool; anything else adds nothing.
            let Some(kind) = tool.markup() else { return false };
            session.clear_selection();
            let edits = marks.into_iter().map(|(page, quads)| {
                Edit::AddAnnotation(pdfcraft_engine::NewAnnotation {
                    page,
                    shape: pdfcraft_engine::Shape::TextMarkup { kind, quads },
                    style: prefs.style(tool),
                    contents: String::new(),
                    author: prefs.author.clone(),
                })
            });
            session.pending_edit = session.selection_marks_edit(edits.collect(), head_page_of(&selection));
        }
        // Copy is dispatched through the app after the view borrow ends.
        SelectionAction::Copy => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_margin_keeps_rotated_hits_and_selection_rectangles_with_the_body() {
        let glyph = |word: &str, y: f32| pdfcraft_render::TextGlyph {
            text: word.into(),
            rect: [10., y, 20., y + 8.],
            quad: [[10., y], [20., y], [20., y + 8.], [10., y + 8.]],
            direction: [1., 0.],
        };
        let text = PageText::new(vec![glyph("First", 50.), glyph("Footer", 93.), glyph("Last", 67.)], vec![0, 1, 2], vec![false; 3], false);
        let layer = AppText::new(&text, 90, (200., 100.), 10);
        let footer = layer.to_shown(15., 97.);
        assert_eq!(layer.glyph_box_at(footer), None);
        assert_eq!(layer.glyph_at(footer), Some(2));
        let page = layer.shown_rect([0., 0., 200., 100.]);
        assert_eq!(layer.glyphs_in(page), [0, 2]);
        assert_eq!(layer.line_rects(0..3), [layer.shown_rect(text.glyphs[0].rect), layer.shown_rect(text.glyphs[2].rect)]);
        assert_eq!(layer.text_of(0..3), "First\nLast");
        assert_eq!(AppText::new(&text, 90, (200., 200.), 10).text_of(0..3), text.text_of(0..3));
    }

    /// A selection that covers a page whose text is not read yet gives no text: a copy waits instead of copying short.
    #[test]
    fn selected_text_is_none_while_a_covered_page_is_unread() {
        let mut texts = HashMap::new();
        texts.insert(0, Arc::new(PageText::empty()));
        let sizes = [(300.0, 200.0); 2];
        let selection = TextSelection::new(0, FwSpan::run(0, 1, 0));
        let empty = HashSet::new();
        let doc = DocTexts::new(&texts, &empty, 0, &sizes, 0);
        assert_eq!(selection.unread_pages(&doc), vec![1]);
        assert_eq!(selection.text(&doc), None);
        assert!(!selection_has_text(&selection, &doc));
        let failed = HashSet::from([1]);
        let doc = DocTexts::new(&texts, &failed, 0, &sizes, 0);
        assert!(selection.unread_pages(&doc).is_empty(), "a page that failed is not waited for");
        assert!(!selection_has_text(&selection, &doc), "two empty layers hold no text");
    }

    /// Scoped `DocTexts` lazily resolves inline, overflow block, and out-of-range tail pages, and
    /// `selection_has_text` matches `TextSelection::text` without allocating the selected string.
    #[test]
    fn scoped_doc_texts_and_selection_has_text_match_full_extraction() {
        let make_page = |word: &str, y: f32| {
            let g = pdfcraft_render::TextGlyph {
                text: word.into(),
                rect: [10.0, y, 40.0, y + 10.0],
                quad: [[10.0, y], [40.0, y], [40.0, y + 10.0], [10.0, y + 10.0]],
                direction: [1.0, 0.0],
            };
            Arc::new(PageText::new(vec![g], vec![0], vec![false], false))
        };
        let mut texts = HashMap::new();
        for p in 0..13 {
            texts.insert(p, make_page("Word", 20.0));
        }
        // Page 13 sits inside `sizes` and only has text inside the bottom 10% footer margin.
        texts.insert(13, make_page("Footer", 94.0));
        // Page 14 sits beyond `sizes.len()` to exercise the tail chunk fallback.
        texts.insert(14, make_page("Tail", 20.0));
        let sizes = [(200.0, 100.0); 14];
        let failed = HashSet::from([15]);
        let doc = DocTexts::new(&texts, &failed, 0, &sizes, 10);
        for p in 0..=15 {
            assert!(doc.app(p).is_some(), "page {p} should resolve lazily");
        }
        assert!(doc.app(16).is_none());

        let body_sel = TextSelection::new(0, FwSpan::run(0, 12, 0));
        assert!(selection_has_text(&body_sel, &doc));
        assert!(body_sel.text(&doc).is_some_and(|t| !t.is_empty()));

        let footer_only = TextSelection::new(13, FwSpan::run(0, 13, 0));
        assert!(!selection_has_text(&footer_only, &doc));
        assert!(footer_only.text(&doc).is_some_and(|t| t.is_empty()));

        let tail_and_failed = TextSelection::new(14, FwSpan::run(0, 15, 0));
        assert!(selection_has_text(&tail_and_failed, &doc));
        assert_eq!(tail_and_failed.text(&doc).as_deref(), Some("Tail"));

        let unread = TextSelection::new(13, FwSpan::run(0, 16, 0));
        assert!(!selection_has_text(&unread, &doc));
        assert_eq!(unread.text(&doc), None);

        let col_hit = TextSelection::new(0, FwSpan::column(Point::new(0.0, 0.0), Point::new(50.0, 50.0)));
        assert!(selection_has_text(&col_hit, &doc));
        let col_miss = TextSelection::new(0, FwSpan::column(Point::new(120.0, 0.0), Point::new(180.0, 50.0)));
        assert!(!selection_has_text(&col_miss, &doc));
    }
}
