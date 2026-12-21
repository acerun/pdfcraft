//! Text extraction (bootstrap for `pdfcraft-text`, architecture §8).
//!
//! A hayro `Device` that ignores paint and records every glyph: its Unicode value (ToUnicode →
//! encoding → glyph name fallbacks, handled by hayro) and its box in *page view space*, i.e.
//! points with the origin at the top-left of the displayed page, rotation applied, y down. The UI
//! maps view space to the screen with a single scale.
//!
//! On top of the glyph list: line grouping (baseline clustering), word gaps, plain-text output,
//! case-insensitive search and reading-order selection.

use craft_pdf::interpret::font::Glyph;
use craft_pdf::interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, InterpreterCache, InterpreterSettings, InterpreterWarning, Paint, PathDrawMode,
    SoftMask, interpret_page,
};
use craft_pdf::syntax::Pdf;
use kurbo::{Affine, BezPath, Rect, Shape};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;
use std::sync::OnceLock;

/// Why extracting a page's text failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtractError {
    MissingPage,
    Cancelled,
    Failed(String),
}

/// Semantic exclusions for statistics. Untagged text is retained; no layout guess is made.
#[derive(Clone, Debug, Default)]
pub struct TextFilter {
    pub tables: bool,
    pub code: bool,
    /// Exclude Figure-marked text and invisible text layers, including OCR.
    pub images: bool,
    /// Exclude `/ActualText` that marks no glyph, whose words are drawn as outlines or pictures:
    /// a page's own text, for deciding whether it still needs reading from its pixels.
    pub painted: bool,
    /// Page-local MCIDs whose structure ancestors match the selected exclusions.
    pub mcids: HashSet<i32>,
}

impl TextFilter {
    fn excludes(&self, tag: &[u8], mcid: Option<i32>) -> bool {
        (self.tables && matches!(tag, b"Table" | b"TR" | b"TH" | b"TD" | b"THead" | b"TBody" | b"TFoot"))
            || (self.code && tag == b"Code")
            || (self.images && tag == b"Figure")
            || mcid.is_some_and(|id| self.mcids.contains(&id))
    }
}

mod search;
pub use search::{HyphenBreak, OwnerRun, SearchPage};

/// Whether `(x, y)` lies in or on the convex quadrilateral `quad`, whichever way it winds. A
/// quad with a NaN corner, or no area, holds nothing.
fn quad_contains(quad: &[[f32; 2]; 4], x: f32, y: f32) -> bool {
    let (mut positive, mut negative) = (false, false);
    for (k, a) in quad.iter().enumerate() {
        let b = quad[(k + 1) % 4];
        let cross = (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0]);
        positive |= cross > 0.0;
        negative |= cross < 0.0;
        if cross.is_nan() {
            return false;
        }
    }
    positive != negative
}

/// Maximum UTF-8 bytes stored inline inside [`GlyphText`] without a heap allocation.
const INLINE_GLYPH_MAX: usize = 14;

/// Compact UTF-8 text of one PDF glyph.
///
/// Stores up to 14 UTF-8 bytes inline with zero heap allocation (covering virtually every Latin,
/// CJK, symbol, and ligature glyph), spilling to `Box<str>` only for longer `/ActualText` spans.
#[derive(Clone)]
pub enum GlyphText {
    /// Inline UTF-8 bytes (`bytes[..usize::from(len)]` is valid UTF-8).
    Inline { len: u8, bytes: [u8; INLINE_GLYPH_MAX] },
    /// Heap-allocated UTF-8 text for spans longer than 14 bytes.
    Heap(Box<str>),
}

impl GlyphText {
    /// An empty glyph text (inline, zero heap allocation).
    pub const EMPTY: Self = Self::Inline { len: 0, bytes: [0; INLINE_GLYPH_MAX] };

    /// Creates a `GlyphText` from a string slice, storing up to 14 UTF-8 bytes inline.
    pub fn from_str_inline(s: &str) -> Self {
        let raw = s.as_bytes();
        if raw.len() <= INLINE_GLYPH_MAX {
            let mut bytes = [0u8; INLINE_GLYPH_MAX];
            bytes[..raw.len()].copy_from_slice(raw);
            Self::Inline { len: raw.len() as u8, bytes }
        } else {
            Self::Heap(Box::from(s))
        }
    }

    /// Creates a `GlyphText` from a single Unicode scalar value (always inline, zero allocation).
    pub fn from_char(c: char) -> Self {
        let mut bytes = [0u8; INLINE_GLYPH_MAX];
        let len = c.encode_utf8(&mut bytes).len() as u8;
        Self::Inline { len, bytes }
    }

    /// Views the glyph's text as a string slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, bytes } => {
                let n = usize::from(*len).min(INLINE_GLYPH_MAX);
                std::str::from_utf8(&bytes[..n]).unwrap_or("")
            }
            Self::Heap(s) => s,
        }
    }

    /// Consumes `self` and returns an owned `String`.
    pub fn into_string(self) -> String {
        match self {
            Self::Inline { .. } => self.as_str().to_owned(),
            Self::Heap(s) => s.into_string(),
        }
    }

    /// Heap-allocated byte capacity owned by this glyph (`0` when stored inline).
    #[inline]
    pub fn capacity(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(s) => s.len(),
        }
    }

    /// Appends `extra` to this glyph's text, spilling to the heap if it exceeds inline storage.
    pub fn push_str(&mut self, extra: &str) {
        if extra.is_empty() {
            return;
        }
        match self {
            Self::Inline { len, bytes } => {
                let cur = usize::from(*len).min(INLINE_GLYPH_MAX);
                let add = extra.as_bytes();
                if let Some(total) = cur.checked_add(add.len())
                    && total <= INLINE_GLYPH_MAX
                {
                    bytes[cur..total].copy_from_slice(add);
                    *len = total as u8;
                } else {
                    let mut out = String::with_capacity(cur.saturating_add(add.len()));
                    out.push_str(std::str::from_utf8(&bytes[..cur]).unwrap_or(""));
                    out.push_str(extra);
                    *self = Self::Heap(out.into_boxed_str());
                }
            }
            Self::Heap(s) => {
                let mut out = String::with_capacity(s.len().saturating_add(extra.len()));
                out.push_str(s);
                out.push_str(extra);
                *s = out.into_boxed_str();
            }
        }
    }
}

impl Default for GlyphText {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Deref for GlyphText {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for GlyphText {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for GlyphText {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for GlyphText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for GlyphText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for GlyphText {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for GlyphText {}

impl std::hash::Hash for GlyphText {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq<str> for GlyphText {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for GlyphText {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for GlyphText {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<GlyphText> for str {
    #[inline]
    fn eq(&self, other: &GlyphText) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<GlyphText> for &str {
    #[inline]
    fn eq(&self, other: &GlyphText) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<GlyphText> for String {
    #[inline]
    fn eq(&self, other: &GlyphText) -> bool {
        self.as_str() == other.as_str()
    }
}

impl From<&str> for GlyphText {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str_inline(s)
    }
}

impl From<String> for GlyphText {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= INLINE_GLYPH_MAX { Self::from_str_inline(&s) } else { Self::Heap(s.into_boxed_str()) }
    }
}

impl From<Box<str>> for GlyphText {
    #[inline]
    fn from(s: Box<str>) -> Self {
        if s.len() <= INLINE_GLYPH_MAX { Self::from_str_inline(&s) } else { Self::Heap(s) }
    }
}

impl From<char> for GlyphText {
    #[inline]
    fn from(c: char) -> Self {
        Self::from_char(c)
    }
}

impl From<GlyphText> for String {
    #[inline]
    fn from(g: GlyphText) -> Self {
        g.into_string()
    }
}

/// One glyph on the page.
#[derive(Clone, Debug, PartialEq)]
pub struct TextGlyph {
    /// The glyph's Unicode text: one character, or several for a ligature.
    pub text: GlyphText,
    /// Box in page view space (points, y down): [x0, y0, x1, y1]. The bounding box of `quad`.
    pub rect: [f32; 4],
    /// The glyph's em box in page view space, as it is drawn (rotated, skewed or mirrored): the
    /// start and end of its edge towards the next line, then the end and start of the opposite
    /// edge. `quad[0]` → `quad[1]` runs in the writing direction.
    pub quad: [[f32; 2]; 4],
    /// Unit vector of the writing direction in page view space (`[1, 0]`: left to right).
    pub direction: [f32; 2],
}

impl TextGlyph {
    /// Whether the glyph's centre lies above the selection's footer margin.
    /// An infinite cutoff keeps the original unfiltered text layer.
    pub fn above(&self, bottom: f32) -> bool {
        bottom == f32::INFINITY || self.rect[1].midpoint(self.rect[3]) < bottom
    }
}

/// `s` folded for case-insensitive search, one character for one character.
///
/// The dotted and dotless i of Turkish and Azerbaijani (`İ` U+0130, `ı` U+0131) and the Latin
/// `I`/`i` all fold to `i`. `str::to_lowercase` follows no locale: it turns `İ` into `i` plus a
/// combining dot (two characters) and leaves `ı` alone, so neither `İSTANBUL` nor `IRMAK` could
/// be found by typing `istanbul` or `ırmak`. Search can't know the document's language, so the
/// four are treated as one letter; this only adds matches where an `ı` or `İ` is involved.
/// Greek sigma's normal and word-final forms (`σ`/`ς`) both fold to `σ`, as does `Σ`.
pub fn fold_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'I' | 'i' | '\u{130}' | '\u{131}' => out.push('i'),
            'Σ' | 'σ' | 'ς' => out.push('σ'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// Byte ranges in `text` where `needle` occurs, with the find bar's rules ([`PageText::find_opts`]):
/// case folded unless `case_sensitive`, any run of whitespace matching one space, and with
/// `whole_words` only where no letter or digit adjoins the match. At most `limit` ranges, in order
/// and not overlapping. Find and replace matches a paragraph's text with it, so what the find bar
/// highlights is what gets replaced.
pub fn find_in_text(text: &str, needle: &str, case_sensitive: bool, whole_words: bool, limit: usize) -> Vec<std::ops::Range<usize>> {
    search::find_in_text(text, needle, case_sensitive, whole_words, limit)
}

/// `text`'s lines and runs of white space as one line, a query for [`PageText::find`]: a line
/// break is a single space, except where the page search reads none (between two Chinese or
/// Japanese characters, after a soft hyphen), where a space would stop the query matching.
pub fn query_of_lines(text: &str) -> String {
    search::query_of_lines(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageFingerprint {
    glyphs_ptr: usize,
    glyphs_len: usize,
    line_of_ptr: usize,
    line_of_len: usize,
    space_before_ptr: usize,
    space_before_len: usize,
    truncated: bool,
}

impl PageFingerprint {
    #[inline]
    fn of(page: &PageText) -> Self {
        Self {
            glyphs_ptr: page.glyphs.as_ptr().addr(),
            glyphs_len: page.glyphs.len(),
            line_of_ptr: page.line_of.as_ptr().addr(),
            line_of_len: page.line_of.len(),
            space_before_ptr: page.space_before.as_ptr().addr(),
            space_before_len: page.space_before.len(),
            truncated: page.truncated,
        }
    }
}

struct CachedIndex<T>(OnceLock<Box<(PageFingerprint, T)>>);

impl<T> CachedIndex<T> {
    const fn new() -> Self {
        Self(OnceLock::new())
    }

    #[inline]
    fn get_or_init(&self, fp: PageFingerprint, init: impl FnOnce() -> T) -> &T {
        &self.0.get_or_init(|| Box::new((fp, init()))).1
    }

    #[inline]
    fn get_or_init_matching(&self, fp: PageFingerprint, init: impl FnOnce() -> T) -> Option<&T> {
        let entry = self.0.get_or_init(|| Box::new((fp, init())));
        (entry.0 == fp).then_some(&entry.1)
    }
}

/// Opaque lazy caches for [`PageText`] (compact search index and O(log L) line spatial index).
///
/// Kept public with private internals so struct-update syntax (`PageText { glyphs, ..Default::default() }`)
/// remains usable from outside `pdfcraft-render`.
pub struct PageTextCaches {
    search: CachedIndex<SearchPage>,
    lines: CachedIndex<LineIndex>,
}

impl PageTextCaches {
    /// Creates empty lazy caches.
    pub const fn new() -> Self {
        Self { search: CachedIndex::new(), lines: CachedIndex::new() }
    }
}

impl Default for PageTextCaches {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for PageTextCaches {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl PartialEq for PageTextCaches {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for PageTextCaches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageTextCaches").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
struct LineRun {
    line_id: u32,
    has_line_id: bool,
    glyph_start: u32,
    glyph_end: u32,
    ink_span: (f32, f32),
}

#[derive(Clone, Copy, Debug)]
struct PageLine {
    line_id: u32,
    has_line_id: bool,
    glyph_start: u32,
    glyph_end: u32,
    /// Encloses every `g.rect` and every finite corner of every `g.quad` in `glyph_start..glyph_end`.
    bbox: [f32; 4],
    /// Prefix max of `bbox[3]` across `0..=idx` in `by_y0` order (enables O(log L) interval search).
    prefix_max_y1: f32,
}

#[derive(Clone, Debug)]
struct LineIndex {
    /// Contiguous runs partitioning `0..glyphs.len()` in reading order.
    runs: Box<[LineRun]>,
    /// Regular finite lines sorted by `(bbox[1], glyph_start)`, augmented with `prefix_max_y1`.
    by_y0: Box<[PageLine]>,
    /// Runs containing any non-finite or inverted glyph box (empty on well-formed pages).
    irregular: Box<[LineRun]>,
    /// Precomputed barcode line IDs (from `barcode_rows`).
    barcode_lines: HashSet<u32>,
}

struct RunSummary {
    run: LineRun,
    rect_bbox: [f32; 4],
    spatial_bbox: [f32; 4],
    regular: bool,
}

fn summarize_run(page: &PageText, start: usize, end: usize, line_id: u32, has_line_id: bool) -> Option<RunSummary> {
    let slice = page.glyphs.get(start..end)?;
    let first = slice.first()?;
    let (glyph_start, glyph_end) = (u32::try_from(start).ok()?, u32::try_from(end).ok()?);
    let mut rect_bbox = first.rect;
    let mut spatial_bbox = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    let (mut ink_x0, mut ink_x1) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut all_x0, mut all_x1) = (f32::INFINITY, f32::NEG_INFINITY);
    let mut regular = true;

    for (offset, g) in slice.iter().enumerate() {
        if offset > 0 {
            union(&mut rect_bbox, &g.rect);
        }
        let rect_ok = g.rect.iter().all(|v| v.is_finite()) && g.rect[0] <= g.rect[2] && g.rect[1] <= g.rect[3];
        let quad_ok = g.quad.iter().all(|p| p[0].is_finite() && p[1].is_finite());
        regular &= rect_ok && quad_ok;
        if rect_ok {
            union(&mut spatial_bbox, &g.rect);
        }
        if quad_ok {
            for p in &g.quad {
                spatial_bbox[0] = spatial_bbox[0].min(p[0]);
                spatial_bbox[1] = spatial_bbox[1].min(p[1]);
                spatial_bbox[2] = spatial_bbox[2].max(p[0]);
                spatial_bbox[3] = spatial_bbox[3].max(p[1]);
            }
        }
        all_x0 = all_x0.min(g.rect[0]);
        all_x1 = all_x1.max(g.rect[2]);
        if !g.text.trim().is_empty() {
            ink_x0 = ink_x0.min(g.rect[0]);
            ink_x1 = ink_x1.max(g.rect[2]);
        }
    }
    let ink_span = if ink_x0 <= ink_x1 { (ink_x0, ink_x1) } else { (all_x0, all_x1) };
    regular &= spatial_bbox.iter().all(|v| v.is_finite()) && spatial_bbox[0] <= spatial_bbox[2] && spatial_bbox[1] <= spatial_bbox[3];
    Some(RunSummary { run: LineRun { line_id, has_line_id, glyph_start, glyph_end, ink_span }, rect_bbox, spatial_bbox, regular })
}

impl LineIndex {
    fn build(page: &PageText) -> Self {
        let n = page.glyphs.len();
        let lined = n.min(page.line_of.len());
        let mut runs: Vec<LineRun> = Vec::new();
        let mut by_y0: Vec<PageLine> = Vec::new();
        let mut irregular: Vec<LineRun> = Vec::new();
        let mut barcode_meta: Vec<(u32, usize, [f32; 4])> = Vec::new();

        let mut push_run = |start: usize, end: usize, line_id: u32, has_line_id: bool| {
            let Some(summary) = summarize_run(page, start, end, line_id, has_line_id) else { return };
            runs.push(summary.run);
            if has_line_id {
                barcode_meta.push((line_id, end.saturating_sub(start), summary.rect_bbox));
            }
            if summary.regular {
                by_y0.push(PageLine {
                    line_id,
                    has_line_id,
                    glyph_start: summary.run.glyph_start,
                    glyph_end: summary.run.glyph_end,
                    bbox: summary.spatial_bbox,
                    prefix_max_y1: summary.spatial_bbox[3],
                });
            } else {
                irregular.push(summary.run);
            }
        };

        let mut i = 0usize;
        while i < lined {
            let line_id = page.line_of[i];
            let start = i;
            i += 1;
            while i < lined && page.line_of[i] == line_id {
                i += 1;
            }
            push_run(start, i, line_id, true);
        }
        if lined < n {
            push_run(lined, n, 0, false);
        }

        by_y0.sort_by(|a, b| a.bbox[1].total_cmp(&b.bbox[1]).then_with(|| a.glyph_start.cmp(&b.glyph_start)));
        let mut max_y1 = f32::NEG_INFINITY;
        for line in &mut by_y0 {
            max_y1 = max_y1.max(line.bbox[3]);
            line.prefix_max_y1 = max_y1;
        }

        let barcode_lines = if barcode_meta.is_empty() {
            HashSet::new()
        } else {
            let rows: Vec<(usize, [f32; 4])> = barcode_meta.iter().map(|&(_, count, bb)| (count, bb)).collect();
            barcode_meta.iter().zip(barcode_rows(&rows)).filter(|(_, barcode)| *barcode).map(|((id, _, _), _)| *id).collect()
        };

        Self { runs: runs.into_boxed_slice(), by_y0: by_y0.into_boxed_slice(), irregular: irregular.into_boxed_slice(), barcode_lines }
    }

    fn run_for(&self, i: usize) -> Option<LineRun> {
        let target = u32::try_from(i).ok()?;
        let idx = self.runs.partition_point(|r| r.glyph_start <= target).checked_sub(1)?;
        let run = *self.runs.get(idx)?;
        (target < run.glyph_end).then_some(run)
    }

    fn line_span(&self, i: usize) -> Option<(f32, f32)> {
        let run = self.run_for(i)?;
        run.has_line_id.then_some(run.ink_span)
    }

    /// Returns `(lo, hi)` such that every line in `by_y0` whose y-interval overlaps `[y0, y1]`
    /// lies within `lo..hi`.
    fn y_range(&self, y0: f32, y1: f32) -> (usize, usize) {
        if y0.is_nan() || y1.is_nan() || y0 > y1 {
            return (0, 0);
        }
        let hi = self.by_y0.partition_point(|l| l.bbox[1] <= y1);
        let lo = self.by_y0.get(..hi).map_or(0, |s| s.partition_point(|l| l.prefix_max_y1 < y0));
        (lo, hi)
    }
}

struct NearestState {
    x: f32,
    y: f32,
    bottom: f32,
    on_row: Option<(usize, f32, f32)>,
    any: Option<(usize, f32, f32)>,
}

impl NearestState {
    fn new(x: f32, y: f32, bottom: f32) -> Self {
        Self { x, y, bottom, on_row: None, any: None }
    }

    #[inline]
    fn centre_distance(&self, g: &TextGlyph) -> f32 {
        let (cx, cy) = (g.quad.iter().map(|q| q[0]).sum::<f32>() / 4.0, g.quad.iter().map(|q| q[1]).sum::<f32>() / 4.0);
        (cx - self.x).powi(2) + (cy - self.y).powi(2)
    }

    #[inline]
    fn best_d(&self) -> f32 {
        self.any.map_or(f32::INFINITY, |(_, d, _)| if d.is_nan() { f32::INFINITY } else { d })
    }

    fn scan_range(&mut self, glyphs: &[TextGlyph], start: usize, end: usize, update_row: bool) {
        let closer = |best: Option<(usize, f32, f32)>, i: usize, d: f32, c: f32| {
            best.is_none_or(|(bi, b, bc)| d.total_cmp(&b).then(c.total_cmp(&bc)).then(i.cmp(&bi)).is_lt())
        };
        for (offset, g) in glyphs.get(start..end).unwrap_or_default().iter().enumerate() {
            if !g.above(self.bottom) {
                continue;
            }
            let i = start + offset;
            let dx = if self.x < g.rect[0] {
                g.rect[0] - self.x
            } else if self.x > g.rect[2] {
                self.x - g.rect[2]
            } else {
                0.0
            };
            let dy = if self.y < g.rect[1] {
                g.rect[1] - self.y
            } else if self.y > g.rect[3] {
                self.y - g.rect[3]
            } else {
                0.0
            };
            let c = self.centre_distance(g);
            if update_row && dy == 0.0 && closer(self.on_row, i, dx, c) {
                self.on_row = Some((i, dx, c));
            }
            let d = dx + dy * 3.0;
            if closer(self.any, i, d, c) {
                self.any = Some((i, d, c));
            }
        }
    }
}

/// The text of one page, in content order, with line structure.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageText {
    pub glyphs: Vec<TextGlyph>,
    /// For each glyph: its line index (lines are in reading order, top to bottom).
    pub line_of: Vec<u32>,
    /// `true` when a word break precedes the glyph on the same line.
    pub space_before: Vec<bool>,
    /// The page's content was cut at the renderer's limits (#623), so this text is incomplete:
    /// whatever the cut part drew is missing, and a search over it can miss.
    pub truncated: bool,
    /// Lazy search and line-index caches (opaque; ignored by `Clone` and `PartialEq`).
    #[doc(hidden)]
    pub caches: PageTextCaches,
}

impl PageText {
    /// An empty page text layer.
    pub const fn empty() -> Self {
        Self::new(Vec::new(), Vec::new(), Vec::new(), false)
    }

    /// Constructs a `PageText` with empty lazy caches.
    pub const fn new(glyphs: Vec<TextGlyph>, line_of: Vec<u32>, space_before: Vec<bool>, truncated: bool) -> Self {
        Self { glyphs, line_of, space_before, truncated, caches: PageTextCaches::new() }
    }

    /// Returns the lazily constructed compact [`SearchPage`] for this page.
    pub fn search_page(&self) -> &SearchPage {
        self.caches.search.get_or_init(PageFingerprint::of(self), || SearchPage::from_page_text(self))
    }

    fn with_line_index<R>(&self, f: impl FnOnce(&LineIndex) -> R) -> R {
        let fp = PageFingerprint::of(self);
        if let Some(idx) = self.caches.lines.get_or_init_matching(fp, || LineIndex::build(self)) {
            f(idx)
        } else {
            let fresh = LineIndex::build(self);
            f(&fresh)
        }
    }
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// Text of glyphs `range` with spaces and line breaks reconstructed.
    pub fn text_of(&self, range: std::ops::Range<usize>) -> String {
        self.text_above(range, f32::INFINITY)
    }

    /// Reading-order text above a horizontal cutoff in the page's top-left-origin view space.
    /// Glyph indices continue to refer to the unfiltered text layer.
    pub fn text_above(&self, range: std::ops::Range<usize>, bottom: f32) -> String {
        let mut s = String::new();
        let mut prev_line = None;
        for i in range {
            let Some(g) = self.glyphs.get(i) else { break };
            if !g.above(bottom) {
                continue;
            }
            if prev_line.is_some() {
                if prev_line != Some(self.line_of[i]) {
                    s.push('\n');
                } else if self.space_before[i] {
                    s.push(' ');
                }
            }
            s.push_str(&g.text);
            prev_line = Some(self.line_of[i]);
        }
        s
    }

    pub fn plain_text(&self) -> String {
        self.text_of(0..self.glyphs.len())
    }

    /// Case-insensitive search. Returns glyph ranges of every match (words may span line breaks,
    /// which count as a single space, or as nothing where the line runs on between two Chinese or
    /// Japanese characters or ends in a soft hyphen: there a query with a space across the break
    /// doesn't match, and one without does; a ligature matches its letters, and a word divided by a
    /// hyphen at a line end matches whole as well as with the hyphen).
    pub fn find(&self, needle: &str) -> Vec<std::ops::Range<usize>> {
        self.find_opts(needle, false, false)
    }

    /// Search with Acrobat's find options: case-sensitive, whole words only.
    pub fn find_opts(&self, needle: &str, case_sensitive: bool, whole_words: bool) -> Vec<std::ops::Range<usize>> {
        self.find_opts_limited(needle, case_sensitive, whole_words, usize::MAX)
    }

    /// Search with Acrobat's find options, returning at most `limit` glyph ranges.
    pub fn find_opts_limited(&self, needle: &str, case_sensitive: bool, whole_words: bool, limit: usize) -> Vec<std::ops::Range<usize>> {
        let fp = PageFingerprint::of(self);
        if let Some(sp) = self.caches.search.get_or_init_matching(fp, || SearchPage::from_page_text(self)) {
            sp.find_opts(needle, case_sensitive, whole_words, limit)
        } else {
            SearchPage::from_page_text(self).find_opts(needle, case_sensitive, whole_words, limit)
        }
    }

    /// Glyph ranges of the matches a character matcher finds in the page text (words and lines
    /// separated by one space, original case). Used for pattern search (Search & Redact).
    pub fn find_with(&self, matcher: impl Fn(&[char]) -> Vec<std::ops::Range<usize>>) -> Vec<std::ops::Range<usize>> {
        let mut chars: Vec<char> = Vec::new();
        // `None` is a word or line separator inserted between glyphs. It is not part of either
        // glyph, so a match that starts or ends on it must not take the neighbouring glyph.
        let mut owner: Vec<Option<usize>> = Vec::new();
        for (i, g) in self.glyphs.iter().enumerate() {
            let gap = self.space_before.get(i).copied().unwrap_or(false) || self.line_of.get(i) != self.line_of.get(i.saturating_sub(1));
            if i > 0 && gap && chars.last().is_some_and(|c| *c != ' ') {
                chars.push(' ');
                owner.push(None);
            }
            for c in g.text.chars() {
                chars.push(if c.is_whitespace() { ' ' } else { c });
                owner.push(Some(i));
            }
        }
        matcher(&chars)
            .into_iter()
            .filter_map(|r| {
                if r.start >= r.end || r.end > chars.len() {
                    return None;
                }
                let glyphs = owner.get(r.start..r.end)?;
                let start = glyphs.iter().find_map(|g| *g)?;
                let end = glyphs.iter().rev().find_map(|g| *g)?.checked_add(1)?;
                (start < end).then_some(start..end)
            })
            .collect()
    }

    /// Index of the first glyph whose box holds a view-space point: the text under the pointer.
    pub fn glyph_at(&self, x: f32, y: f32) -> Option<usize> {
        self.glyph_at_above(x, y, f32::INFINITY)
    }

    /// Index of the first glyph above `bottom` whose box holds a view-space point.
    pub fn glyph_at_above(&self, x: f32, y: f32, bottom: f32) -> Option<usize> {
        if x.is_nan() || y.is_nan() || self.glyphs.is_empty() {
            return None;
        }
        self.with_line_index(|idx| self.glyph_at_indexed(idx, x, y, bottom))
    }

    /// Whether `(x, y)` lies over text above `bottom`: either inside a glyph box or inside a
    /// normal inter-word space between consecutive glyphs on the same line (excluding wide column
    /// gutters, margins, and empty areas).
    pub fn has_text_at_above(&self, x: f32, y: f32, bottom: f32) -> bool {
        if x.is_nan() || y.is_nan() || self.glyphs.is_empty() {
            return false;
        }
        self.with_line_index(|idx| {
            if self.glyph_at_indexed(idx, x, y, bottom).is_some() {
                return true;
            }
            let (lo, hi) = idx.y_range(y, y);
            for line in idx.by_y0.get(lo..hi).unwrap_or_default() {
                if line.bbox[3] < y || x < line.bbox[0] || x > line.bbox[2] {
                    continue;
                }
                let Some(slice) = self.glyphs.get(line.glyph_start as usize..line.glyph_end as usize) else {
                    continue;
                };
                for pair in slice.windows(2) {
                    let (a, b) = (&pair[0], &pair[1]);
                    if !a.above(bottom) || !b.above(bottom) {
                        continue;
                    }
                    let y0 = a.rect[1].min(b.rect[1]);
                    let y1 = a.rect[3].max(b.rect[3]);
                    if y < y0 || y > y1 {
                        continue;
                    }
                    let gap = if a.rect[2] <= x && x <= b.rect[0] {
                        b.rect[0] - a.rect[2]
                    } else if b.rect[2] <= x && x <= a.rect[0] {
                        a.rect[0] - b.rect[2]
                    } else {
                        continue;
                    };
                    let line_h = (a.rect[3] - a.rect[1]).max(b.rect[3] - b.rect[1]).max(4.0);
                    if gap <= 1.25 * line_h {
                        return true;
                    }
                }
            }
            false
        })
    }

    fn glyph_at_indexed(&self, idx: &LineIndex, x: f32, y: f32, bottom: f32) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut scan = |start: usize, end: usize| {
            if best.is_some_and(|b| start >= b) {
                return;
            }
            let stop = end.min(best.unwrap_or(end));
            if let Some(slice) = self.glyphs.get(start..stop)
                && let Some(rel) = slice.iter().position(|g| g.above(bottom) && x >= g.rect[0] && x <= g.rect[2] && y >= g.rect[1] && y <= g.rect[3])
            {
                best = Some(start + rel);
            }
        };
        let (lo, hi) = idx.y_range(y, y);
        for line in idx.by_y0.get(lo..hi).unwrap_or_default() {
            if line.bbox[3] >= y && x >= line.bbox[0] && x <= line.bbox[2] {
                scan(line.glyph_start as usize, line.glyph_end as usize);
            }
        }
        for run in &idx.irregular {
            scan(run.glyph_start as usize, run.glyph_end as usize);
        }
        best
    }

    /// Index of the glyph nearest to a view-space point (for selection anchors).
    ///
    /// A glyph whose drawn em box (`quad`) holds the point wins. Skewed or turned text has bounding
    /// boxes wider than the glyphs, so the box of the letter before overlaps this one and would
    /// otherwise be found first (#3693). Failing that, the nearest bounding box wins, vertical
    /// distance weighing more, and a tie goes to the glyph whose centre is closer. A point level
    /// with some text prefers the nearest glyph of that row, so past the end of a short table cell
    /// a longer cell in the next row does not win; but a point in the leading right beside another
    /// line, parted by a gutter (see [`Self::gutter_between`]) from the row level with it, takes
    /// that line: between two lines of one column, it is not taken by another column's line that
    /// different baselines put level. Nor is a point beside a barcode drawn with a font taken by
    /// the code's row level with it.
    pub fn nearest(&self, x: f32, y: f32) -> Option<usize> {
        self.nearest_above(x, y, f32::INFINITY)
    }

    /// The nearest selectable glyph, using the same hit testing as [`Self::nearest`].
    pub fn nearest_above(&self, x: f32, y: f32, bottom: f32) -> Option<usize> {
        if self.glyphs.is_empty() {
            return None;
        }
        if !x.is_finite() || !y.is_finite() {
            return self.nearest_above_linear(x, y, bottom);
        }
        self.with_line_index(|idx| self.nearest_above_indexed(idx, x, y, bottom))
    }

    fn nearest_inside_indexed(&self, idx: &LineIndex, x: f32, y: f32, bottom: f32) -> Option<usize> {
        let centre_distance = |g: &TextGlyph| {
            let (cx, cy) = (g.quad.iter().map(|q| q[0]).sum::<f32>() / 4.0, g.quad.iter().map(|q| q[1]).sum::<f32>() / 4.0);
            (cx - x).powi(2) + (cy - y).powi(2)
        };
        let mut inside: Option<(usize, f32)> = None;
        let mut scan = |start: usize, end: usize| {
            for (offset, g) in self.glyphs.get(start..end).unwrap_or_default().iter().enumerate() {
                if g.above(bottom) && quad_contains(&g.quad, x, y) {
                    let i = start + offset;
                    let cd = centre_distance(g);
                    if inside.is_none_or(|(bi, bcd)| cd.total_cmp(&bcd).then_with(|| i.cmp(&bi)).is_lt()) {
                        inside = Some((i, cd));
                    }
                }
            }
        };
        let (lo, hi) = idx.y_range(y, y);
        for line in idx.by_y0.get(lo..hi).unwrap_or_default() {
            if line.bbox[3] >= y && x >= line.bbox[0] && x <= line.bbox[2] {
                scan(line.glyph_start as usize, line.glyph_end as usize);
            }
        }
        for run in &idx.irregular {
            scan(run.glyph_start as usize, run.glyph_end as usize);
        }
        inside.map(|(i, _)| i)
    }

    fn nearest_above_indexed(&self, idx: &LineIndex, x: f32, y: f32, bottom: f32) -> Option<usize> {
        if let Some(inside) = self.nearest_inside_indexed(idx, x, y, bottom) {
            return Some(inside);
        }
        let mut state = NearestState::new(x, y, bottom);
        let (lo, hi) = idx.y_range(y, y);
        for line in idx.by_y0.get(lo..hi).unwrap_or_default() {
            if line.bbox[3] >= y {
                state.scan_range(&self.glyphs, line.glyph_start as usize, line.glyph_end as usize, true);
            }
        }
        for run in &idx.irregular {
            state.scan_range(&self.glyphs, run.glyph_start as usize, run.glyph_end as usize, true);
        }
        // Scan downward (`bbox[1] > y` is monotonically non-decreasing).
        for line in idx.by_y0.get(hi..).unwrap_or_default() {
            let best_d = state.best_d();
            let dy = line.bbox[1] - y;
            if dy * 3.0 > best_d {
                break;
            }
            let dx = if x < line.bbox[0] {
                line.bbox[0] - x
            } else if x > line.bbox[2] {
                x - line.bbox[2]
            } else {
                0.0
            };
            if dx + dy * 3.0 <= best_d {
                state.scan_range(&self.glyphs, line.glyph_start as usize, line.glyph_end as usize, false);
            }
        }
        // Scan upward over `0..hi` (skipping lines already visited because `bbox[3] >= y`).
        for line in idx.by_y0.get(..hi).unwrap_or_default().iter().rev() {
            if line.bbox[3] >= y {
                continue;
            }
            let best_d = state.best_d();
            if line.prefix_max_y1 < y && (y - line.prefix_max_y1) * 3.0 > best_d {
                break;
            }
            let dy = y - line.bbox[3];
            let dx = if x < line.bbox[0] {
                line.bbox[0] - x
            } else if x > line.bbox[2] {
                x - line.bbox[2]
            } else {
                0.0
            };
            if dx + dy * 3.0 <= best_d {
                state.scan_range(&self.glyphs, line.glyph_start as usize, line.glyph_end as usize, false);
            }
        }
        self.resolve_nearest_row(idx, x, y, state.on_row, state.any)
    }

    fn nearest_above_linear(&self, x: f32, y: f32, bottom: f32) -> Option<usize> {
        let mut state = NearestState::new(x, y, bottom);
        let inside = self
            .glyphs
            .iter()
            .enumerate()
            .filter(|(_, g)| g.above(bottom) && quad_contains(&g.quad, x, y))
            .min_by(|a, b| state.centre_distance(a.1).total_cmp(&state.centre_distance(b.1)))
            .map(|(i, _)| i);
        if inside.is_some() {
            return inside;
        }
        state.scan_range(&self.glyphs, 0, self.glyphs.len(), true);
        self.with_line_index(|idx| self.resolve_nearest_row(idx, x, y, state.on_row, state.any))
    }

    fn resolve_nearest_row(
        &self,
        idx: &LineIndex,
        x: f32,
        y: f32,
        on_row: Option<(usize, f32, f32)>,
        any: Option<(usize, f32, f32)>,
    ) -> Option<usize> {
        match (on_row, any) {
            // The point sits in the leading right beside another line (within half its height), and
            // a gutter parts it from the row level with it: that row is another column's.
            (Some((r, _, _)), Some((i, _, _))) if r != i => {
                let (Some(g), Some(n)) = (self.glyphs.get(r), self.glyphs.get(i)) else { return Some(r) };
                let beside = (n.rect[1] - y).max(y - n.rect[3]) <= (n.rect[3] - n.rect[1]) * 0.5;
                let h = g.rect[3] - g.rect[1];
                // From the far end of the row's line, so its column's shorter lines count too.
                let toward_right = x > g.rect[2];
                let span = idx.line_span(r);
                let from = span.map_or(if toward_right { g.rect[2] } else { g.rect[0] }, |(l0, l1)| if toward_right { l0 } else { l1 });
                let reach = h * GUTTER_ROWS;
                // A barcode drawn with a font has a row at every height beside it; the point is only
                // on one of them when it is over the code.
                let off_barcode =
                    span.is_some_and(|(r0, r1)| !(r0..=r1).contains(&x)) && self.line_of.get(r).is_some_and(|l| idx.barcode_lines.contains(l));
                Some(if off_barcode || (beside && self.gutter_strip_indexed(idx, (from, x), (y - reach, y + reach), h).is_some()) { i } else { r })
            }
            (on_row, any) => on_row.or(any).map(|(i, _, _)| i),
        }
    }

    /// The word around glyph `i` as its first and last glyph (double-click): it stops at word
    /// gaps, blank glyphs and line ends.
    pub fn word_at(&self, i: usize) -> Option<(usize, usize)> {
        self.glyphs.get(i)?;
        let blank = |k: usize| self.glyphs.get(k).is_none_or(|g| g.text.trim().is_empty());
        // Glyph `k` (≥ 1) follows glyph `k - 1` with no word gap or line break between them.
        let joined = |k: usize| !self.space_before.get(k).copied().unwrap_or(true) && self.line_of.get(k - 1) == self.line_of.get(k);
        let mut first = i;
        while first > 0 && joined(first) && !blank(first - 1) {
            first -= 1;
        }
        let mut last = i;
        while joined(last + 1) && !blank(last + 1) {
            last += 1;
        }
        Some((first, last))
    }

    /// The line around glyph `i` as its first and last glyph (triple-click). A line's glyphs are
    /// consecutive.
    pub fn line_at(&self, i: usize) -> Option<(usize, usize)> {
        self.glyphs.get(i)?;
        self.with_line_index(|idx| {
            let run = idx.run_for(i)?;
            if !run.has_line_id {
                return None;
            }
            Some((run.glyph_start as usize, (run.glyph_end as usize).checked_sub(1)?))
        })
    }

    /// Merge the boxes of `range` into one rectangle per line (for highlighting).
    pub fn line_rects(&self, range: std::ops::Range<usize>) -> Vec<[f32; 4]> {
        self.merged_rects(range)
    }

    /// Highlight rectangles of the selected glyphs above the footer margin.
    pub fn line_rects_above(&self, range: std::ops::Range<usize>, bottom: f32) -> Vec<[f32; 4]> {
        if bottom == f32::INFINITY {
            return self.line_rects(range);
        }
        let indices = range.start..range.end.min(self.glyphs.len());
        self.merged_rects(indices.filter(|&i| self.glyphs[i].above(bottom)))
    }

    /// One rectangle per run of consecutive glyphs on one line, for glyph indices in ascending
    /// order (a reading-order range, or [`Self::glyphs_in`]). A run stops at a skipped glyph, so
    /// the rectangle never covers text that is not selected.
    pub fn glyph_rects(&self, glyphs: &[usize]) -> Vec<[f32; 4]> {
        self.merged_rects(glyphs.iter().copied())
    }

    fn merged_rects(&self, glyphs: impl IntoIterator<Item = usize>) -> Vec<[f32; 4]> {
        let mut out: Vec<(u32, usize, [f32; 4])> = Vec::new();
        for i in glyphs {
            let (Some(g), Some(&line)) = (self.glyphs.get(i), self.line_of.get(i)) else { break };
            match out.last_mut() {
                Some((l, last, r)) if *l == line && last.checked_add(1) == Some(i) => {
                    *last = i;
                    union(r, &g.rect);
                }
                _ => out.push((line, i, g.rect)),
            }
        }
        out.into_iter().map(|(_, _, r)| r).collect()
    }

    /// The anchor and head for [`Self::visual_between`] that take two units (words or lines, each
    /// as its first and last glyph in reading order) whole, from `unit` to `to`: the earlier
    /// unit's left end and the later one's right end, earlier meaning on a higher row, or on the
    /// same row and to the left. Reading order may have them the other way round (a drag from a
    /// right-hand cell down into a left-hand one), and a right-to-left word reads from its right
    /// end, so the ends are taken by position.
    pub fn row_ends(&self, unit: (usize, usize), to: (usize, usize)) -> (usize, usize) {
        // A unit's outer glyphs: its leftmost and rightmost, whatever its reading order.
        let outer = |(i, j): (usize, usize)| match (self.glyphs.get(i), self.glyphs.get(j)) {
            (Some(g), Some(h)) if h.rect[0] < g.rect[0] => (j, i),
            _ => (i, j),
        };
        let ((unit_left, unit_right), (to_left, to_right)) = (outer(unit), outer(to));
        let later = match (self.glyphs.get(unit_left), self.glyphs.get(to_left)) {
            (Some(a), Some(b)) => {
                let dy = (b.rect[1] + b.rect[3] - a.rect[1] - a.rect[3]) / 2.0;
                let h = (a.rect[3] - a.rect[1]).min(b.rect[3] - b.rect[1]);
                if dy.abs() > h / 2.0 { dy > 0.0 } else { b.rect[0] > a.rect[0] }
            }
            _ => to.0 > unit.0,
        };
        if later { (unit_left, to_right) } else { (unit_right, to_left) }
    }

    /// What a drag from glyph `anchor` to glyph `head` selects by visual rows, as Preview selects
    /// it, where reading order between them would not follow the rows: on one row, the row's
    /// glyphs from one end to the other, as [`Self::glyphs_in`] takes them; over several, the rest
    /// of the top row from the upper end, the rows between and the bottom row up to the lower end.
    ///
    /// A table reads column by column, so a drag across its columns would take the first column
    /// down to the drag's end and the next ones from the top, and a row whose cells came apart
    /// reads its last cells after the table. Rows are used when reading order strays above or
    /// below the rows the drag covers, or when the drag ends in another column than it started
    /// in: the two glyphs' lines don't overlap side by side, or the pointer, at `head_x` (view
    /// space) when known, ended past the end of both of them. `None` otherwise
    /// (running text, a drag down one article or table column): the reading-order range is the
    /// answer.
    pub fn visual_between(&self, anchor: usize, head: usize, head_x: Option<f32>) -> Option<Vec<usize>> {
        let (a, h) = (self.glyphs.get(anchor)?, self.glyphs.get(head)?);
        if self.line_of.get(anchor)? == self.line_of.get(head)? {
            return None;
        }
        // Rows mean nothing in vertical writing or turned text: two vertical columns at one
        // height are not a row. Right-to-left rows are still rows.
        let horizontal = |g: &TextGlyph| g.direction[1].abs() <= WORD_GAP;
        if !horizontal(a) || !horizontal(h) {
            return None;
        }
        let centre = |g: &TextGlyph| (g.rect[1] + g.rect[3]) / 2.0;
        let (upper, lower) = if centre(a) <= centre(h) { (a, h) } else { (h, a) };
        let (top, bottom) = (upper.rect[1].min(lower.rect[1]), upper.rect[3].max(lower.rect[3]));
        let range = self.glyphs.get(anchor.min(head)..=anchor.max(head))?;
        let strays = !range.iter().all(|g| (top..=bottom).contains(&centre(g)));
        // One row: each one's centre lies within the other's height.
        let within = |y: f32, g: &TextGlyph| (g.rect[1]..=g.rect[3]).contains(&y);
        let one_row = within(centre(upper), lower) && within(centre(lower), upper);
        let spans = self.line_span(anchor).zip(self.line_span(head));
        // From the anchor to where the pointer ended (or the head glyph), across a gutter no text
        // of these rows crosses: another column. Word gaps in a column, however wide a justified
        // line spreads them, are crossed by the other rows' text.
        // From the far end of the anchor's line, so its column's other lines count wherever along
        // the line the drag started.
        let to_x = head_x.unwrap_or((h.rect[0] + h.rect[2]) / 2.0);
        let a_x = (a.rect[0] + a.rect[2]) / 2.0;
        let from = spans.map_or(a_x, |((a0, a1), _)| if to_x >= a_x { a0 } else { a1 });
        let strip = self.gutter_strip(from, to_x, top, bottom, a.rect[3] - a.rect[1]);
        let other_column = strip.is_some();
        if !strays && (one_row || !other_column) {
            return None;
        }
        // From one column of running text into the next, reading order carries the text on (the
        // rest of one column, then the start of the next); rows would interleave the columns. One
        // row shows too little of the columns, so a drag along one looks at the rows around it.
        let lh = a.rect[3] - a.rect[1];
        let (near_top, near_bottom) = if one_row { (top - lh * GUTTER_ROWS, bottom + lh * GUTTER_ROWS) } else { (top, bottom) };
        let strip = if one_row { self.gutter_strip(from, to_x, near_top, near_bottom, lh) } else { strip };
        if let Some(strip) = strip
            && self.running_text_beside(strip, from.min(to_x), from.max(to_x), near_top, near_bottom)
        {
            return None;
        }
        let picked = if one_row {
            self.glyphs_in([a.rect[0].min(h.rect[0]), top, a.rect[2].max(h.rect[2]), bottom])
        } else {
            // Rows run left to right from the upper end; other writing keeps reading order.
            let ltr = |g: &TextGlyph| g.direction[0] > 0.0 && g.direction[1].abs() <= WORD_GAP && !g.text.chars().any(is_rtl);
            if !ltr(upper) || !ltr(lower) {
                return None;
            }
            // The rows take only lines reaching into the columns the drag went through: none left
            // of everywhere it has been (the column beside a right-hand one), and, when it stayed
            // in one column (reading order only strayed, as when a justified line's last word is
            // read late), none right of it either. Across columns, rows run on to their end.
            let ((a0, a1), (b0, b1)) = spans?;
            let pointer = head_x.filter(|x| x.is_finite());
            let left = a0.min(b0).min(pointer.unwrap_or(f32::INFINITY));
            let right = if other_column { f32::INFINITY } else { a1.max(b1).max(pointer.unwrap_or(f32::NEG_INFINITY)) };
            let mut lines: BTreeMap<u32, (f32, f32)> = BTreeMap::new();
            for (g, &l) in self.glyphs.iter().zip(&self.line_of) {
                if (top..=bottom).contains(&centre(g)) && !g.text.trim().is_empty() {
                    let span = lines.entry(l).or_insert((f32::INFINITY, f32::NEG_INFINITY));
                    *span = (span.0.min(g.rect[0]), span.1.max(g.rect[2]));
                }
            }
            let in_column = |l: u32| lines.get(&l).is_some_and(|&(l0, l1)| l0.max(left) < l1.min(right));
            // Across columns, nearly every row of a table has cells side by side; a column of
            // running text beside a sidebar or a figure caption has many rows with nothing beside
            // them. Rows would interleave the two, so reading order is kept. The whole rows of the
            // band within the columns, not just the glyphs picked: the bottom row is cut off at the
            // pointer and may show a single cell, and text left of the drag is no part of the rows.
            if other_column {
                let band: Vec<usize> = (0..self.glyphs.len())
                    .filter(|&i| self.glyphs.get(i).is_some_and(|g| (top..=bottom).contains(&centre(g))))
                    .filter(|&i| self.line_of.get(i).is_some_and(|&l| in_column(l)))
                    .collect();
                let (multi, rows) = self.cell_rows(&band);
                if (multi as f32) < rows as f32 * ROW_CELLS {
                    return None;
                }
            }
            let wanted = |(g, &l): (&TextGlyph, &u32)| {
                let (cx, cy) = ((g.rect[0] + g.rect[2]) / 2.0, centre(g));
                let on_top_row = cy <= upper.rect[3];
                let on_bottom_row = cy >= lower.rect[1];
                (top..=bottom).contains(&cy) && (!on_top_row || cx >= upper.rect[0]) && (!on_bottom_row || cx <= lower.rect[2]) && in_column(l)
            };
            self.glyphs.iter().zip(&self.line_of).enumerate().filter(|(_, gl)| wanted(*gl)).map(|(i, _)| i).collect()
        };
        // The same glyphs as reading order, in running text: its text is the better copy. In a
        // table (pieces side by side on a row) the rows give the copy its row-by-row order.
        let (lo, hi) = (anchor.min(head), anchor.max(head));
        let same = picked.first() == Some(&lo) && picked.last() == Some(&hi) && picked.len() == hi - lo + 1;
        if same && !self.side_by_side(&picked) {
            return None;
        }
        (!picked.is_empty()).then_some(picked)
    }

    /// Whether two of the lines `glyphs` fall on sit side by side on one row, as table cells do.
    /// Only the first [`SIDE_BY_SIDE_LINES`] lines are compared.
    fn side_by_side(&self, glyphs: &[usize]) -> bool {
        let mut lines: Vec<(u32, [f32; 4])> = Vec::new();
        for &i in glyphs {
            let (Some(g), Some(&l)) = (self.glyphs.get(i), self.line_of.get(i)) else { continue };
            if let Some((last, bb)) = lines.last_mut()
                && *last == l
            {
                union(bb, &g.rect);
            } else if lines.len() >= SIDE_BY_SIDE_LINES {
                break;
            } else {
                lines.push((l, g.rect));
            }
        }
        lines.iter().enumerate().any(|(k, (_, a))| {
            lines.iter().skip(k + 1).any(|(_, b)| {
                let (ca, cb) = ((a[1] + a[3]) / 2.0, (b[1] + b[3]) / 2.0);
                (b[1]..=b[3]).contains(&ca) && (a[1]..=a[3]).contains(&cb)
            })
        })
    }

    /// The visual rows of the visible glyphs `glyphs` (by vertical position, whichever lines they
    /// belong to), as how many have two or more cells (a gap of [`ROW_CELL_GAP`] line heights between
    /// glyphs) and how many there are. A statement row written as one long line with wide gaps
    /// counts as cells, as a table row of separate lines does.
    fn cell_rows(&self, glyphs: &[usize]) -> (usize, usize) {
        let mut ink: Vec<(f32, f32, f32, f32)> = glyphs
            .iter()
            .filter_map(|&i| self.glyphs.get(i))
            .filter(|g| !g.text.trim().is_empty())
            .map(|g| ((g.rect[1] + g.rect[3]) / 2.0, g.rect[0], g.rect[2], g.rect[3] - g.rect[1]))
            .collect();
        ink.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut rows, mut multi) = (0usize, 0usize);
        let mut start = 0;
        while start < ink.len() {
            // A row runs while the centres stay within 0.6 line heights of the row's first glyph.
            let (cy0, h0) = (ink[start].0, ink[start].3.max(0.1));
            let end = start + ink[start..].iter().take_while(|g| (g.0 - cy0).abs() <= h0 * 0.6).count().max(1);
            let mut row: Vec<(f32, f32)> = ink[start..end].iter().map(|g| (g.1, g.2)).collect();
            row.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut reach = f32::NEG_INFINITY;
            let gap = row.iter().any(|&(x0, x1)| {
                let wide = reach.is_finite() && x0 - reach > h0 * ROW_CELL_GAP;
                reach = reach.max(x1);
                wide
            });
            rows += 1;
            multi += usize::from(gap);
            start = end;
        }
        (multi, rows)
    }

    /// Whether a column gutter lies between `x0` and `x1` (either order) in the rows whose
    /// centres lie between `top` and `bottom`: a vertical strip at least `width` wide that no
    /// glyph of those rows crosses, with at least two lines of text on each side of it between
    /// `x0` and `x1`, or beyond either when the strip reaches it (columns' baselines need not
    /// line up). The gap a justified line leaves between two words has only that line beyond it.
    #[cfg(test)]
    fn gutter_between(&self, x0: f32, x1: f32, top: f32, bottom: f32, width: f32) -> bool {
        self.gutter_strip(x0, x1, top, bottom, width).is_some()
    }

    /// [`Self::gutter_between`]'s gutter, as its left and right edges.
    fn gutter_strip(&self, x0: f32, x1: f32, top: f32, bottom: f32, width: f32) -> Option<(f32, f32)> {
        self.with_line_index(|idx| self.gutter_strip_indexed(idx, (x0, x1), (top, bottom), width))
    }

    fn gutter_strip_indexed(&self, idx: &LineIndex, (x0, x1): (f32, f32), (top, bottom): (f32, f32), width: f32) -> Option<(f32, f32)> {
        let (lo, hi) = (x0.min(x1), x0.max(x1));
        if !(hi - lo >= width && width > 0.0) {
            return None;
        }
        let (ylo, yhi) = idx.y_range(top, bottom);
        // The rows' glyphs as (centre, left, right), top to bottom.
        let mut rows: Vec<(f32, f32, f32)> = Vec::new();
        let mut collect_rows = |start: usize, end: usize| {
            for g in self.glyphs.get(start..end).unwrap_or_default() {
                let cy = (g.rect[1] + g.rect[3]) / 2.0;
                if (top..=bottom).contains(&cy) {
                    rows.push((cy, g.rect[0], g.rect[2]));
                }
            }
        };
        for line in idx.by_y0.get(ylo..yhi).unwrap_or_default() {
            if line.bbox[3] >= top {
                collect_rows(line.glyph_start as usize, line.glyph_end as usize);
            }
        }
        for run in &idx.irregular {
            collect_rows(run.glyph_start as usize, run.glyph_end as usize);
        }
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Two lines of text on each side of the strip g0..g1: glyphs whose centres lie within half
        // a width of the previous one's (rows is sorted by centre) are on its line.
        let lines_beside = |side: &dyn Fn(f32, f32) -> bool| {
            let (mut lines, mut last) = (0usize, f32::NEG_INFINITY);
            for &(cy, _, _) in rows.iter().filter(|&&(_, a, b)| side(a, b)) {
                if cy - last > width * 0.5 {
                    lines += 1;
                }
                last = cy;
            }
            lines
        };
        // Text within lo..hi counts, so a column beyond the span parts nothing inside it; but a
        // strip running on to either end, where the point is out in a gap, is a gutter if a
        // column lies beyond it.
        let parted = |g0: f32, g1: f32| {
            let left = if g0 <= lo { f32::NEG_INFINITY } else { lo };
            let right = if g1 >= hi { f32::INFINITY } else { hi };
            lines_beside(&|_, b| (left..=g0).contains(&b)) >= 2 && lines_beside(&|a, _| (g1..=right).contains(&a)) >= 2
        };
        let mut spans: Vec<(f32, f32)> = rows.iter().filter(|&&(_, a, b)| b > lo && a < hi).map(|&(_, a, b)| (a, b)).collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut covered = lo;
        for (s0, s1) in spans {
            if s0 - covered >= width && parted(covered, s0) {
                return Some((covered, s0));
            }
            covered = covered.max(s1);
        }
        (hi - covered >= width && parted(covered, hi)).then_some((covered, hi))
    }

    /// Whether the lines between `top` and `bottom` on each side of the gutter `g0..g1` are
    /// running text: one column a side (no two lines side by side), most of its lines (at least
    /// half: paragraphs' first and last lines fall short) starting and ending at about the same
    /// place, at least half as wide as the gutter and [`RUNNING_TEXT_EMS`] line heights wide.
    /// Table cells, terms and form labels are short or ragged beside a wide gap, or sit several
    /// to a row. Only the lines ending after `lo` on the left, and starting before `hi`
    /// (or right after the gutter) on the right, count.
    fn running_text_beside(&self, (g0, g1): (f32, f32), lo: f32, hi: f32, top: f32, bottom: f32) -> bool {
        let mut lines: BTreeMap<u32, [f32; 4]> = BTreeMap::new();
        self.with_line_index(|idx| {
            let (ylo, yhi) = idx.y_range(top, bottom);
            let mut scan = |start: usize, end: usize, line_id: u32, has_line_id: bool| {
                if !has_line_id {
                    return;
                }
                for g in self.glyphs.get(start..end).unwrap_or_default() {
                    if (top..=bottom).contains(&((g.rect[1] + g.rect[3]) / 2.0)) && !g.text.trim().is_empty() {
                        lines.entry(line_id).and_modify(|r| union(r, &g.rect)).or_insert(g.rect);
                    }
                }
            };
            for line in idx.by_y0.get(ylo..yhi).unwrap_or_default() {
                if line.bbox[3] >= top {
                    scan(line.glyph_start as usize, line.glyph_end as usize, line.line_id, line.has_line_id);
                }
            }
            for run in &idx.irregular {
                scan(run.glyph_start as usize, run.glyph_end as usize, run.line_id, run.has_line_id);
            }
        });
        let gutter = g1 - g0;
        let column = |side: Vec<[f32; 4]>| {
            let n = side.len();
            if n < 2 {
                return false;
            }
            let (x0, x1) = side.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), r| (a.min(r[0]), b.max(r[2])));
            let w = x1 - x0;
            let one_a_row = side.iter().enumerate().all(|(k, a)| {
                side.iter().skip(k + 1).all(|b| {
                    let (ca, cb) = ((a[1] + a[3]) / 2.0, (b[1] + b[3]) / 2.0);
                    !((b[1]..=b[3]).contains(&ca) || (a[1]..=a[3]).contains(&cb))
                })
            });
            let starts = side.iter().filter(|r| r[0] <= x0 + w * RUNNING_TEXT_RAG).count();
            let ends = side.iter().filter(|r| r[2] >= x1 - w * RUNNING_TEXT_RAG).count();
            let tallest = side.iter().map(|r| r[3] - r[1]).fold(0.0f32, f32::max);
            one_a_row && w >= gutter * 0.5 && w >= tallest * RUNNING_TEXT_EMS && starts * 2 >= n && ends * 2 >= n
        };
        let reach = hi.max(g1 + gutter);
        let left: Vec<[f32; 4]> = lines.values().filter(|r| r[2] <= g0 && r[2] >= lo).copied().collect();
        let right: Vec<[f32; 4]> = lines.values().filter(|r| r[0] >= g1 && r[0] <= reach).copied().collect();
        left.len() <= SIDE_BY_SIDE_LINES && right.len() <= SIDE_BY_SIDE_LINES && column(left) && column(right)
    }

    /// The lines that are rows of a barcode drawn with a font (a QR or Aztec code), as the layout
    /// finds them: such rows read after all other text.
    #[cfg(test)]
    fn barcode_lines(&self) -> HashSet<u32> {
        self.with_line_index(|idx| idx.barcode_lines.clone())
    }

    /// The left and right edges of the ink of the line glyph `i` is on: spaces padding it out (a
    /// heading indented with spaces past a barcode beside it) are not where its text is. A line of
    /// spaces only spans its spaces.
    fn line_span(&self, i: usize) -> Option<(f32, f32)> {
        self.glyphs.get(i)?;
        self.with_line_index(|idx| idx.line_span(i))
    }

    /// The glyphs whose centre lies inside `rect` (view space, corners in either order), in
    /// reading order: what a column selection covers (Alt/Option-drag, Acrobat's column select).
    /// A glyph only partly inside counts when its centre is, so a rectangle drawn a little into
    /// the next column does not pick up the edge of its text.
    pub fn glyphs_in(&self, rect: [f32; 4]) -> Vec<usize> {
        let (x0, x1) = (rect[0].min(rect[2]), rect[0].max(rect[2]));
        let (y0, y1) = (rect[1].min(rect[3]), rect[1].max(rect[3]));
        if x0.is_nan() || x1.is_nan() || y0.is_nan() || y1.is_nan() || self.glyphs.is_empty() {
            return Vec::new();
        }
        self.with_line_index(|idx| {
            let (lo, hi) = idx.y_range(y0, y1);
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for line in idx.by_y0.get(lo..hi).unwrap_or_default() {
                if line.bbox[3] >= y0 && line.bbox[0] <= x1 && line.bbox[2] >= x0 {
                    ranges.push((line.glyph_start as usize, line.glyph_end as usize));
                }
            }
            for run in &idx.irregular {
                ranges.push((run.glyph_start as usize, run.glyph_end as usize));
            }
            ranges.sort_unstable_by_key(|&(start, _)| start);
            let mut out = Vec::new();
            for (start, end) in ranges {
                for (offset, g) in self.glyphs.get(start..end).unwrap_or_default().iter().enumerate() {
                    let (cx, cy) = ((g.rect[0] + g.rect[2]) / 2.0, (g.rect[1] + g.rect[3]) / 2.0);
                    if (x0..=x1).contains(&cx) && (y0..=y1).contains(&cy) {
                        out.push(start + offset);
                    }
                }
            }
            out
        })
    }

    /// The text of a column selection ([`Self::glyphs_in`]) as it looks on the page: one row per
    /// visual line, top to bottom. Pieces of different lines that sit side by side (table cells,
    /// newspaper columns) share a row and are separated by a tab, so a pasted table lands in
    /// spreadsheet cells. Rows of right-to-left text put their pieces right to left. When any
    /// selected glyph does not run horizontally (CJK vertical writing, turned text, a page shown
    /// turned by `/Rotate`) rows mean nothing, and the lines come out one per row in reading order
    /// instead.
    pub fn column_text(&self, glyphs: &[usize]) -> String {
        // The selected glyphs of each line, with their box: (glyphs, bbox). A line is cut where a gap wider than one run
        // of text can hold separates two glyphs (`arrange` joins runs on one baseline into a line, as table cells are), so
        // cells keep their tab.
        let mut lines: Vec<(Vec<usize>, [f32; 4])> = Vec::new();
        let mut line_ids: Vec<u32> = Vec::new();
        let mut previous: Option<&TextGlyph> = None;
        for &i in glyphs {
            let (Some(g), Some(&line)) = (self.glyphs.get(i), self.line_of.get(i)) else { continue };
            let apart = previous.is_some_and(|p| {
                let h = (p.rect[3] - p.rect[1]).max(g.rect[3] - g.rect[1]);
                g.rect[0] - p.rect[2] >= CELL_GAP * h
            });
            previous = Some(g);
            match (lines.last_mut(), line_ids.last()) {
                (Some((members, bb)), Some(&l)) if l == line && !apart => {
                    members.push(i);
                    union(bb, &g.rect);
                }
                _ => {
                    lines.push((vec![i], g.rect));
                    line_ids.push(line);
                }
            }
        }
        // Within the layout's own tolerance for reading a glyph as unturned.
        let vertical = glyphs.iter().any(|&i| self.glyphs.get(i).is_some_and(|g| g.direction[1].abs() > WORD_GAP));
        let piece = |members: &[usize]| {
            let mut s = String::new();
            let mut prev: Option<usize> = None;
            for &i in members {
                let Some(g) = self.glyphs.get(i) else { continue };
                let gap = self.space_before.get(i).copied().unwrap_or(false) || prev.and_then(|p| p.checked_add(1)) != Some(i);
                if prev.is_some() && gap {
                    s.push(' ');
                }
                s.push_str(&g.text);
                prev = Some(i);
            }
            s
        };
        if vertical {
            return lines.iter().map(|(members, _)| piece(members)).collect::<Vec<_>>().join("\n");
        }
        // Rows: a line joins the row whose first line its vertical centre falls within.
        let mut order: Vec<usize> = (0..lines.len()).collect();
        order.sort_by(|a, b| {
            let cy = |k: usize| lines.get(k).map_or(0.0, |(_, bb)| (bb[1] + bb[3]) / 2.0);
            cy(*a).total_cmp(&cy(*b))
        });
        let mut rows: Vec<(f32, f32, Vec<usize>)> = Vec::new();
        for k in order {
            let Some((_, bb)) = lines.get(k) else { continue };
            let cy = (bb[1] + bb[3]) / 2.0;
            match rows.last_mut() {
                Some((top, bottom, members)) if cy >= *top && cy <= *bottom => members.push(k),
                _ => rows.push((bb[1], bb[3], vec![k])),
            }
        }
        let rtl = |members: &[usize]| members.iter().any(|&i| self.glyphs.get(i).is_some_and(|g| g.text.chars().any(is_rtl)));
        let mut out = Vec::with_capacity(rows.len());
        for (_, _, mut members) in rows {
            let right_to_left = members.iter().all(|&k| lines.get(k).is_some_and(|(m, _)| rtl(m)));
            members.sort_by(|a, b| {
                let x = |k: usize| lines.get(k).map_or(0.0, |(_, bb)| bb[0]);
                if right_to_left { x(*b).total_cmp(&x(*a)) } else { x(*a).total_cmp(&x(*b)) }
            });
            let cells: Vec<String> = members.iter().filter_map(|&k| lines.get(k)).map(|(m, _)| piece(m)).collect();
            out.push(cells.join("\t"));
        }
        out.join("\n")
    }
}

/// Line heights above and below a point (or a one-row drag) looked over for a gutter.
const GUTTER_ROWS: f32 = 4.0;
/// The share of a row selection's visual rows that must have cells side by side for the rows to be
/// a table's: a column of running text beside a sidebar has such cells on only some of its rows.
const ROW_CELLS: f32 = 0.75;
/// A gap of this many line heights between two glyphs of a row parts two cells (a word gap is
/// about a third of a line height).
const ROW_CELL_GAP: f32 = 2.0;
/// Running text is at least this many line heights wide; terms, labels and narrow cells are not.
const RUNNING_TEXT_EMS: f32 = 8.0;
/// The share of a column's width its running text's lines may fall short of its edges by.
const RUNNING_TEXT_RAG: f32 = 0.2;
/// Lines a selection compares pairwise to tell a table from running text.
const SIDE_BY_SIDE_LINES: usize = 256;

use craft_pdf::interpret::TransformExt;

mod device;
mod layout;
mod order;

#[cfg(test)]
pub(crate) use device::extract_page;
use device::{CELL_GAP, WORD_GAP};
#[cfg(test)]
use device::{MAX_REDRAW_TEXT, REDRAW_TEXT_BYTES, Replaced, TextDevice, ligature_letters};
pub(crate) use device::{extract_page_filtered, extract_page_with_cache};
pub use layout::layout;
#[cfg(test)]
use layout::{from_upright, to_upright};
use layout::{is_rtl, union};
use order::barcode_rows;
#[cfg(test)]
use order::{Run, Scratch, Seg, collide, restarts_run};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod compact_index_tests {
    use super::{GlyphText, PageText, TextGlyph, quad_contains};

    fn rect_glyph(s: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> TextGlyph {
        TextGlyph { text: s.into(), rect: [x0, y0, x1, y1], quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]], direction: [1.0, 0.0] }
    }

    fn brute_nearest_above(page: &PageText, x: f32, y: f32, bottom: f32) -> Option<usize> {
        let centre_distance = |g: &TextGlyph| {
            let (cx, cy) = (g.quad.iter().map(|q| q[0]).sum::<f32>() / 4.0, g.quad.iter().map(|q| q[1]).sum::<f32>() / 4.0);
            (cx - x).powi(2) + (cy - y).powi(2)
        };
        let inside = page
            .glyphs
            .iter()
            .enumerate()
            .filter(|(_, g)| g.above(bottom) && quad_contains(&g.quad, x, y))
            .min_by(|a, b| centre_distance(a.1).total_cmp(&centre_distance(b.1)))
            .map(|(i, _)| i);
        if inside.is_some() {
            return inside;
        }
        let mut on_row: Option<(usize, f32, f32)> = None;
        let mut any: Option<(usize, f32, f32)> = None;
        let closer = |best: Option<(usize, f32, f32)>, d: f32, c: f32| best.is_none_or(|(_, b, bc)| d.total_cmp(&b).then(c.total_cmp(&bc)).is_lt());
        for (i, g) in page.glyphs.iter().enumerate().filter(|(_, g)| g.above(bottom)) {
            let dx = if x < g.rect[0] {
                g.rect[0] - x
            } else if x > g.rect[2] {
                x - g.rect[2]
            } else {
                0.0
            };
            let dy = if y < g.rect[1] {
                g.rect[1] - y
            } else if y > g.rect[3] {
                y - g.rect[3]
            } else {
                0.0
            };
            let c = centre_distance(g);
            if dy == 0.0 && closer(on_row, dx, c) {
                on_row = Some((i, dx, c));
            }
            let d = dx + dy * 3.0;
            if closer(any, d, c) {
                any = Some((i, d, c));
            }
        }
        page.with_line_index(|idx| page.resolve_nearest_row(idx, x, y, on_row, any))
    }

    #[test]
    fn glyph_text_inlines_short_utf8_and_spills_long_spans() {
        assert!(std::mem::size_of::<GlyphText>() <= 24);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<GlyphText>(), std::mem::size_of::<String>());
        let ascii = GlyphText::from_char('A');
        assert_eq!(ascii, "A");
        assert_eq!(ascii.capacity(), 0);
        let cjk = GlyphText::from("検知機構");
        assert_eq!(cjk.as_str(), "検知機構");
        assert_eq!(cjk.capacity(), 0, "12 UTF-8 bytes stay inline");
        let long = GlyphText::from("0123456789abcde");
        assert_eq!(long.as_str(), "0123456789abcde");
        assert_eq!(long.capacity(), 15);
        let mut grown = GlyphText::from("hello");
        grown.push_str(" world");
        assert_eq!(grown, "hello world");
        assert_eq!(grown.capacity(), 0);
        grown.push_str("!!!!");
        assert_eq!(grown, "hello world!!!!");
        assert_eq!(grown.capacity(), 15);
        assert_eq!(grown.clone().into_string(), "hello world!!!!");
    }

    fn build_column_and_stamp_page() -> PageText {
        let mut glyphs = Vec::new();
        let mut line_of = Vec::new();
        let mut space_before = Vec::new();
        let mut line_id = 0u32;
        // Tall vertical margin stamp spanning the entire page height (exercises prefix_max_y1).
        for k in 0..20 {
            let y = 10.0 + k as f32 * 12.0;
            glyphs.push(TextGlyph {
                text: "V".into(),
                rect: [2.0, y, 8.0, y + 10.0],
                quad: [[2.0, y], [8.0, y], [8.0, y + 10.0], [2.0, y + 10.0]],
                direction: [0.0, 1.0],
            });
            line_of.push(line_id);
            space_before.push(false);
        }
        line_id += 1;
        // Two columns of horizontal lines with overlapping and staggered y intervals.
        for row in 0..12 {
            let y_left = 15.0 + row as f32 * 18.0;
            for c in 0..8 {
                let x = 20.0 + c as f32 * 7.0;
                glyphs.push(rect_glyph("a", x, y_left, x + 6.0, y_left + 10.0));
                line_of.push(line_id);
                space_before.push(false);
            }
            line_id += 1;
            let y_right = 21.0 + row as f32 * 18.0;
            for c in 0..6 {
                let x = 140.0 + c as f32 * 7.0;
                glyphs.push(rect_glyph("b", x, y_right, x + 6.0, y_right + 10.0));
                line_of.push(line_id);
                space_before.push(false);
            }
            line_id += 1;
        }
        PageText::new(glyphs, line_of, space_before, false)
    }

    #[test]
    fn line_index_matches_brute_force_with_columns_and_tall_vertical_stamps() {
        let page = build_column_and_stamp_page();
        for bottom in [f32::INFINITY, 150.0] {
            for ix in 0..20 {
                let x = ix as f32 * 11.0 - 5.0;
                for iy in 0..25 {
                    let y = iy as f32 * 11.0 - 5.0;
                    let brute_box =
                        page.glyphs.iter().position(|g| g.above(bottom) && x >= g.rect[0] && x <= g.rect[2] && y >= g.rect[1] && y <= g.rect[3]);
                    assert_eq!(page.glyph_at_above(x, y, bottom), brute_box, "glyph_at_above({x}, {y}, {bottom})");
                    assert_eq!(page.nearest_above(x, y, bottom), brute_nearest_above(&page, x, y, bottom), "nearest_above({x}, {y}, {bottom})");
                }
            }
        }
        // Check glyphs_in matches brute force in reading order.
        let rect = [15.0, 40.0, 175.0, 140.0];
        let brute_in: Vec<usize> = page
            .glyphs
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                let (cx, cy) = ((g.rect[0] + g.rect[2]) / 2.0, (g.rect[1] + g.rect[3]) / 2.0);
                (rect[0]..=rect[2]).contains(&cx) && (rect[1]..=rect[3]).contains(&cy)
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(page.glyphs_in(rect), brute_in);
        // Check cache invalidates safely if public fields are mutated after caching.
        let mut mutable =
            PageText::new(vec![rect_glyph("a", 0.0, 0.0, 10.0, 10.0), rect_glyph("b", 12.0, 0.0, 22.0, 10.0)], vec![0, 0], vec![false, false], false);
        assert_eq!(mutable.find("ab"), vec![0..2]);
        mutable.space_before = vec![false, true];
        assert_eq!(mutable.find("a b"), vec![0..2]);
        assert!(mutable.find("ab").is_empty());
        assert!(mutable.barcode_lines().is_empty());
    }

    #[test]
    fn has_text_at_above_hits_glyphs_and_word_spaces_but_not_gutters_or_margins() {
        let glyphs =
            vec![rect_glyph("a", 20.0, 20.0, 26.0, 30.0), rect_glyph("b", 30.0, 20.0, 36.0, 30.0), rect_glyph("c", 120.0, 20.0, 126.0, 30.0)];
        let page = PageText::new(glyphs, vec![0, 0, 0], vec![false, true, true], false);

        assert!(page.has_text_at_above(23.0, 25.0, f32::INFINITY), "inside glyph box");
        assert!(page.has_text_at_above(28.0, 25.0, f32::INFINITY), "inside normal inter-word space");
        assert!(!page.has_text_at_above(75.0, 25.0, f32::INFINITY), "wide column gutter is blank");
        assert!(!page.has_text_at_above(5.0, 25.0, f32::INFINITY), "left page margin is blank");
        assert!(!page.has_text_at_above(23.0, 5.0, f32::INFINITY), "above text line is blank");
        assert!(!page.has_text_at_above(23.0, 40.0, f32::INFINITY), "below text line is blank");
        assert!(!page.has_text_at_above(23.0, 25.0, 15.0), "below footer cutoff is blank");
        assert!(!page.has_text_at_above(28.0, 25.0, 15.0), "word space below footer cutoff is blank");
    }
}
