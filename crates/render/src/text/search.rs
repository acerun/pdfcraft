//! Literal search in normalized page text, retaining the original glyph owners.
//!
//! The page text is indexed once into a compact, read-only [`SearchPage`] (~3–4 KB/page)
//! storing normalized `Written` UTF-8, an optional case-folded copy, compact run-length
//! [`OwnerRun`] maps back to glyph indices, zero-width space word-boundary offsets, and
//! [`HyphenBreak`] metadata for line-end hyphens.
//!
//! Words and lines are separated by one space, except where a line of Chinese or Japanese runs
//! on to the next: a break between two such characters is no word break, so it reads as nothing
//! and "検知機構" is found when the line ends after "検知". A Latin compatibility ligature
//! (U+FB00–U+FB06) reads as its letters in the page and in the query, so "office" finds
//! "o\u{FB03}ce". A word divided by a hyphen at the end of a line is also found whole: where a
//! line ends in a hyphen between two letters, the text is searched a second time without the
//! hyphen and the line break ("example" finds "exam-" + "ple") and a third time with the hyphen
//! but without the break ("exam-ple"). A hit in any reading counts; where hits from different
//! readings overlap, the one that starts first is kept (the longer on a tie). A soft hyphen
//! needs no second reading: it draws nothing, and a line that ends in one always runs on.

use super::device::{ligature_letters, ligature_str};
use super::{PageText, fold_case};
use std::ops::Range;

/// How a line ending in a hyphen between two letters is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hyphen {
    /// One word: neither the hyphen nor the break.
    Joined,
    /// A hyphenated compound: the hyphen, but no break.
    Kept,
}

/// Compact mapping from a UTF-8 byte range in a [`SearchPage`] string back to `PageText.glyphs`
/// indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerRun {
    /// Starting byte offset in the normalized UTF-8 string (`raw` or `folded`).
    pub byte_start: u32,
    /// Starting glyph index in `PageText.glyphs`.
    pub glyph: u32,
    /// Bytes per glyph when consecutive glyphs advance by `+1` every `stride` bytes (`1..=255`).
    /// `0` means every byte in this run belongs to `glyph`.
    pub stride: u8,
}

const FLAG_DROPS_SPACE: u8 = 1 << 0;
const FLAG_SPACE_BEFORE_NEXT: u8 = 1 << 1;
const FLAG_ZWS_AFTER_HYPHEN: u8 = 1 << 2;
const FLAG_ZWS_BEFORE_HYPHEN: u8 = 1 << 3;

/// A line-end hyphen dividing letters across two consecutive lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HyphenBreak {
    /// Byte offset of the line-end hyphen in [`SearchPage::raw`].
    pub raw_hyphen_byte: u32,
    /// Byte offset of the line-end hyphen in [`SearchPage::folded`] (equals `raw_hyphen_byte` when
    /// `folded` is empty or shares byte offsets with `raw`).
    pub folded_hyphen_byte: u32,
    /// Glyph index of the hyphen glyph.
    pub hyphen_glyph: u32,
    /// Glyph index of the first glyph on the next line.
    pub next_glyph: u32,
    /// UTF-8 byte length of the hyphen character (`1` for `'-'`, `3` for `'\u{2010}'`).
    pub hyphen_len: u8,
    /// Bitflags recording whether `Written` inserted a space and surrounding zero-width spaces.
    pub flags: u8,
}

/// Compact, read-only per-page search index (~3–4 KB/page instead of ~250 KB `PageText`).
///
/// Serves both fast literal search ([`Self::find_opts`]) and search-result snippets
/// ([`Self::snippet`], [`Self::snippet_parts`]) even after the full `PageText` has been evicted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchPage {
    /// Normalized `Written` UTF-8 (ligatures expanded, invisibles stripped, whitespace collapsed
    /// to `' '`).
    pub raw: Box<str>,
    /// Case-folded normalized `Written` UTF-8 (empty when identical to `raw`).
    pub folded: Box<str>,
    /// Compact glyph-owner map for `raw` (and shared by `folded` when `folded_owners` is `None`).
    pub raw_owners: Box<[OwnerRun]>,
    /// Separate glyph-owner map for `folded` only if case-folding changed UTF-8 byte lengths.
    pub folded_owners: Option<Box<[OwnerRun]>>,
    /// Sorted byte offsets in `raw` preceded by a skipped zero-width space (`U+200B`).
    pub zws_raw: Box<[u32]>,
    /// Sorted byte offsets in `folded` preceded by a skipped zero-width space (`None` when
    /// identical to `zws_raw`).
    pub zws_folded: Option<Box<[u32]>>,
    /// Line-end hyphens dividing letters across lines (typically 0–5 per page).
    pub hyphens: Box<[HyphenBreak]>,
    /// Whether the page's content was cut at renderer limits.
    pub truncated: bool,
}

#[derive(Clone, Copy)]
struct Haystack<'a> {
    text: &'a str,
    owners: &'a [OwnerRun],
    zws: &'a [u32],
}

struct OwnedHaystack {
    text: String,
    owners: Vec<OwnerRun>,
    zws: Vec<u32>,
}

impl OwnedHaystack {
    fn as_view(&self) -> Haystack<'_> {
        Haystack { text: &self.text, owners: &self.owners, zws: &self.zws }
    }
}

#[derive(Clone, Default)]
struct OwnerEncoder {
    runs: Vec<OwnerRun>,
    last_glyph: u32,
    first_glyph_bytes: u32,
}

impl OwnerEncoder {
    fn push(&mut self, byte_start: u32, byte_len: u8, glyph: u32) {
        if byte_len == 0 {
            return;
        }
        if let Some(last) = self.runs.last_mut() {
            if glyph == self.last_glyph && last.stride == 0 {
                self.first_glyph_bytes = self.first_glyph_bytes.saturating_add(u32::from(byte_len));
                return;
            }
            if self.last_glyph != u32::MAX && glyph == self.last_glyph + 1 {
                if last.stride == 0 && self.first_glyph_bytes == u32::from(byte_len) {
                    last.stride = byte_len;
                    self.last_glyph = glyph;
                    return;
                }
                if last.stride == byte_len {
                    self.last_glyph = glyph;
                    return;
                }
            }
        }
        self.runs.push(OwnerRun { byte_start, glyph, stride: 0 });
        self.last_glyph = glyph;
        self.first_glyph_bytes = u32::from(byte_len);
    }
}

struct PendingHyphen {
    raw_hyphen_byte: u32,
    folded_hyphen_byte: u32,
    hyphen_glyph: u32,
    hyphen_len: u8,
    zws_before_hyphen: bool,
    zws_after_hyphen: bool,
}

struct SearchBuilder {
    raw: String,
    folded: String,
    folded_differs: bool,
    raw_owners: OwnerEncoder,
    folded_owners: Option<OwnerEncoder>,
    zws_raw: Vec<u32>,
    zws_folded: Option<Vec<u32>>,
    hyphens: Vec<HyphenBreak>,
    pending_zws: bool,
    last_base: Option<char>,
    last_kept_on_line: Option<char>,
}

impl SearchBuilder {
    fn with_glyph_hint(glyph_count: usize) -> Self {
        Self {
            raw: String::with_capacity(glyph_count),
            folded: String::new(),
            folded_differs: false,
            raw_owners: OwnerEncoder::default(),
            folded_owners: None,
            zws_raw: Vec::new(),
            zws_folded: None,
            hyphens: Vec::new(),
            pending_zws: false,
            last_base: None,
            last_kept_on_line: None,
        }
    }

    fn emit_char(&mut self, c: char, glyph: u32, zws: bool) {
        let mut raw_buf = [0u8; 4];
        let raw_str: &str = c.encode_utf8(&mut raw_buf);
        let raw_len = raw_str.len() as u8;

        let mut fold_buf = [0u8; 16];
        let fold_str = if c.is_ascii() && !c.is_ascii_uppercase() {
            raw_str
        } else {
            let flen = encode_folded(c, &mut fold_buf);
            std::str::from_utf8(&fold_buf[..flen]).unwrap_or("")
        };

        if !self.folded_differs && fold_str != raw_str {
            self.folded.reserve(self.raw.capacity());
            self.folded.push_str(&self.raw);
            self.folded_differs = true;
        }
        if self.folded_differs && self.folded_owners.is_none() && fold_str.len() != raw_str.len() {
            self.folded_owners = Some(self.raw_owners.clone());
            self.zws_folded = Some(self.zws_raw.clone());
        }

        let Ok(raw_pos) = u32::try_from(self.raw.len()) else { return };
        if zws {
            self.zws_raw.push(raw_pos);
        }
        self.raw.push_str(raw_str);
        self.raw_owners.push(raw_pos, raw_len, glyph);

        if self.folded_differs {
            let Ok(mut fold_pos) = u32::try_from(self.folded.len()) else { return };
            if zws && let Some(zf) = &mut self.zws_folded {
                zf.push(fold_pos);
            }
            self.folded.push_str(fold_str);
            if let Some(fo) = &mut self.folded_owners {
                for fc in fold_str.chars() {
                    let flen = fc.len_utf8() as u8;
                    fo.push(fold_pos, flen, glyph);
                    fold_pos = fold_pos.saturating_add(u32::from(flen));
                }
            }
        }
        if !is_variation_selector(c) {
            self.last_base = Some(c);
        }
    }

    fn emit_visible_char(&mut self, c: char, glyph: u32) {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c != ' ' || !self.raw.ends_with(' ') {
            let zws = self.pending_zws && c != ' ';
            self.emit_char(c, glyph, zws);
            self.pending_zws = false;
        }
    }

    fn emit_glyph(&mut self, text: &str, glyph: u32, divides: bool) -> Option<PendingHyphen> {
        let hyphen_at = if divides { text.char_indices().rev().find(|&(_, c)| !is_invisible(c)).map(|(at, _)| at) } else { None };
        let mut pending_hyphen: Option<PendingHyphen> = None;

        for (at, raw_c) in text.char_indices() {
            if raw_c == '\u{AD}' || !is_invisible(raw_c) {
                self.last_kept_on_line = Some(raw_c);
            }
            if is_invisible(raw_c) {
                if raw_c == '\u{200B}' {
                    self.pending_zws = true;
                    if let Some(ph) = &mut pending_hyphen {
                        ph.zws_after_hyphen = true;
                    }
                }
                continue;
            }
            if Some(at) == hyphen_at {
                if let (Ok(raw_b), Ok(fold_b)) =
                    (u32::try_from(self.raw.len()), u32::try_from(if self.folded_differs { self.folded.len() } else { self.raw.len() }))
                {
                    pending_hyphen = Some(PendingHyphen {
                        raw_hyphen_byte: raw_b,
                        folded_hyphen_byte: fold_b,
                        hyphen_glyph: glyph,
                        hyphen_len: raw_c.len_utf8() as u8,
                        zws_before_hyphen: self.pending_zws,
                        zws_after_hyphen: false,
                    });
                }
                self.emit_visible_char(raw_c, glyph);
                continue;
            }
            if let Some(lig) = ligature_str(raw_c) {
                for lc in lig.chars() {
                    self.emit_visible_char(lc, glyph);
                }
            } else {
                self.emit_visible_char(raw_c, glyph);
            }
        }
        pending_hyphen
    }

    fn finish(self, truncated: bool) -> SearchPage {
        SearchPage {
            raw: self.raw.into_boxed_str(),
            folded: if self.folded_differs { self.folded.into_boxed_str() } else { Box::from("") },
            raw_owners: self.raw_owners.runs.into_boxed_slice(),
            folded_owners: self.folded_owners.map(|e| e.runs.into_boxed_slice()),
            zws_raw: self.zws_raw.into_boxed_slice(),
            zws_folded: self.zws_folded.map(Vec::into_boxed_slice),
            hyphens: self.hyphens.into_boxed_slice(),
            truncated,
        }
    }
}

impl SearchPage {
    /// Builds a compact search index from `page` in a single O(G) pass over `page.glyphs`.
    pub fn from_page_text(page: &PageText) -> Self {
        let mut b = SearchBuilder::with_glyph_hint(page.glyphs.len());
        let mut pending_hyphen: Option<PendingHyphen> = None;

        for (i, g) in page.glyphs.iter().enumerate() {
            let Ok(glyph) = u32::try_from(i) else { break };
            let line_break = breaks_before(page, i);
            let soft_break = line_break && b.last_kept_on_line == Some('\u{AD}');
            if line_break {
                b.last_kept_on_line = None;
            }
            let space_before = page.space_before.get(i).copied().unwrap_or(false);

            if let Some(ph) = pending_hyphen.take() {
                let drops_space = !space_before && !soft_break;
                let mut flags = 0u8;
                if drops_space {
                    flags |= FLAG_DROPS_SPACE;
                }
                if space_before {
                    flags |= FLAG_SPACE_BEFORE_NEXT;
                }
                if ph.zws_after_hyphen {
                    flags |= FLAG_ZWS_AFTER_HYPHEN;
                }
                if ph.zws_before_hyphen {
                    flags |= FLAG_ZWS_BEFORE_HYPHEN;
                }
                b.hyphens.push(HyphenBreak {
                    raw_hyphen_byte: ph.raw_hyphen_byte,
                    folded_hyphen_byte: ph.folded_hyphen_byte,
                    hyphen_glyph: ph.hyphen_glyph,
                    next_glyph: glyph,
                    hyphen_len: ph.hyphen_len,
                    flags,
                });
            }

            let joined = line_break && b.last_base.is_some_and(unspaced) && first_visible(page, i).is_some_and(unspaced) && wraps(page, i);
            let gap = space_before || (line_break && !(joined || soft_break));
            if i > 0 && gap && !b.raw.is_empty() && !b.raw.ends_with(' ') {
                b.emit_char(' ', glyph, false);
                b.pending_zws = false;
            }

            let divides = glyph_divides(page, i);
            pending_hyphen = b.emit_glyph(&g.text, glyph, divides);
        }

        b.finish(page.truncated)
    }

    /// Searches this page with Acrobat's find options, returning at most `limit` glyph ranges.
    pub fn find_opts(&self, query: &str, case_sensitive: bool, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
        if limit == 0 || self.raw.is_empty() {
            return Vec::new();
        }
        let needle = normalize_query(query, case_sensitive);
        if needle.is_empty() {
            return Vec::new();
        }
        let use_folded = !case_sensitive && !self.folded.is_empty();
        let src = self.haystack(use_folded);
        if needle.len() > src.text.len() {
            return Vec::new();
        }
        let written = scan_str(src, &needle, whole_words, limit);
        if self.hyphens.is_empty() || !hyphens_may_affect(src.text, &self.hyphens, use_folded, &needle) {
            return written;
        }
        let joined_buf = build_alt_reading(src, &self.hyphens, use_folded, Hyphen::Joined);
        let joined = scan_str(joined_buf.as_view(), &needle, whole_words, limit);
        let kept = if self.hyphens.iter().any(|h| (h.flags & FLAG_DROPS_SPACE) != 0) {
            let kept_buf = build_alt_reading(src, &self.hyphens, use_folded, Hyphen::Kept);
            scan_str(kept_buf.as_view(), &needle, whole_words, limit)
        } else {
            Vec::new()
        };
        merge_readings([written, joined, kept], limit)
    }

    /// Extracts a context snippet of at most `max_chars` characters around `glyph_range` directly
    /// from [`Self::raw`] and [`Self::raw_owners`], without requiring `PageText` to remain resident.
    pub fn snippet(&self, glyph_range: &Range<usize>, max_chars: usize) -> String {
        if max_chars == 0 || self.raw.is_empty() {
            return String::new();
        }
        let Some((start_b, end_b)) = self.glyph_byte_span(glyph_range) else {
            return String::new();
        };
        let Some(hit_slice) = self.raw.get(start_b..end_b) else {
            return String::new();
        };
        let hit_chars = hit_slice.chars().count();
        if hit_chars >= max_chars {
            return hit_slice.chars().take(max_chars).collect();
        }
        let context = max_chars - hit_chars;
        let want_before = context / 2;
        let want_after = context - want_before;
        let before_str = self.raw.get(..start_b).unwrap_or("");
        let after_str = self.raw.get(end_b..).unwrap_or("");
        let lo = nth_char_start_from_end(before_str, want_before);
        let hi = end_b + nth_char_end(after_str, want_after);
        self.raw.get(lo..hi).unwrap_or(hit_slice).trim().to_owned()
    }

    /// Extracts `(before, hit, after)` context strings around `glyph_range` (up to `context_chars`
    /// characters on each side), matching the Search panel's highlighted row layout even after
    /// `PageText` has been evicted.
    pub fn snippet_parts(&self, glyph_range: &Range<usize>, context_chars: usize) -> (String, String, String) {
        if self.raw.is_empty() {
            return (String::new(), String::new(), String::new());
        }
        let Some((start_b, end_b)) = self.glyph_byte_span(glyph_range) else {
            return (String::new(), String::new(), String::new());
        };
        let hit = self.raw.get(start_b..end_b).unwrap_or("").trim().to_owned();
        let before_all = self.raw.get(..start_b).unwrap_or("");
        let after_all = self.raw.get(end_b..).unwrap_or("");
        let lo = nth_char_start_from_end(before_all, context_chars);
        let hi = nth_char_end(after_all, context_chars);
        let before = before_all.get(lo..).unwrap_or("").trim().to_owned();
        let after = after_all.get(..hi).unwrap_or("").trim().to_owned();
        (before, hit, after)
    }

    /// Approximate owned heap bytes of this compact search page (for cache budgeting).
    pub fn heap_bytes(&self) -> usize {
        self.raw
            .len()
            .saturating_add(self.folded.len())
            .saturating_add(self.raw_owners.len().saturating_mul(std::mem::size_of::<OwnerRun>()))
            .saturating_add(self.folded_owners.as_ref().map_or(0, |o| o.len().saturating_mul(std::mem::size_of::<OwnerRun>())))
            .saturating_add(self.zws_raw.len().saturating_mul(std::mem::size_of::<u32>()))
            .saturating_add(self.zws_folded.as_ref().map_or(0, |z| z.len().saturating_mul(std::mem::size_of::<u32>())))
            .saturating_add(self.hyphens.len().saturating_mul(std::mem::size_of::<HyphenBreak>()))
    }

    fn haystack(&self, use_folded: bool) -> Haystack<'_> {
        if use_folded {
            Haystack {
                text: &self.folded,
                owners: self.folded_owners.as_deref().unwrap_or(&self.raw_owners),
                zws: self.zws_folded.as_deref().unwrap_or(&self.zws_raw),
            }
        } else {
            Haystack { text: &self.raw, owners: &self.raw_owners, zws: &self.zws_raw }
        }
    }

    fn glyph_byte_span(&self, range: &Range<usize>) -> Option<(usize, usize)> {
        if range.start >= range.end || self.raw_owners.is_empty() {
            return None;
        }
        let g_start = u32::try_from(range.start).unwrap_or(u32::MAX);
        let g_end = u32::try_from(range.end).unwrap_or(u32::MAX);
        let mut start_b = first_byte_for_glyph(&self.raw_owners, self.raw.len(), g_start);
        let mut end_b = first_byte_for_glyph(&self.raw_owners, self.raw.len(), g_end);
        // Trim any synthetic leading space owned by `range.start`.
        if let Some(slice) = self.raw.get(start_b..end_b)
            && slice.starts_with(' ')
            && slice.len() > 1
        {
            start_b += 1;
        }
        if start_b > end_b {
            end_b = start_b;
        }
        Some((start_b, end_b))
    }
}

fn nth_char_start_from_end(s: &str, count: usize) -> usize {
    if count == 0 {
        return s.len();
    }
    s.char_indices().rev().nth(count.saturating_sub(1)).map_or(0, |(at, _)| at)
}

fn nth_char_end(s: &str, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    s.char_indices().nth(count).map_or(s.len(), |(at, _)| at)
}

fn first_byte_for_glyph(runs: &[OwnerRun], total_len: usize, target_glyph: u32) -> usize {
    let idx = runs.partition_point(|r| r.glyph < target_glyph);
    // Check if the previous run's stride range already covers `target_glyph`.
    if let Some(prev_idx) = idx.checked_sub(1)
        && let Some(prev) = runs.get(prev_idx)
        && prev.stride > 0
    {
        let prev_end = runs.get(idx).map_or(total_len, |n| n.byte_start as usize);
        let count = prev_end.saturating_sub(prev.byte_start as usize) / usize::from(prev.stride);
        let delta = target_glyph.saturating_sub(prev.glyph) as usize;
        if delta < count {
            return (prev.byte_start as usize).saturating_add(delta.saturating_mul(usize::from(prev.stride)));
        }
    }
    runs.get(idx).map_or(total_len, |r| r.byte_start as usize)
}

/// Maps a byte position inside `haystack` back to its owning glyph index in O(log R).
fn owner_at(runs: &[OwnerRun], byte_pos: usize) -> Option<usize> {
    let pos = u32::try_from(byte_pos).ok()?;
    let idx = runs.partition_point(|r| r.byte_start <= pos).checked_sub(1)?;
    let run = runs.get(idx)?;
    let glyph = if run.stride == 0 { run.glyph } else { run.glyph.saturating_add(pos.saturating_sub(run.byte_start) / u32::from(run.stride)) };
    usize::try_from(glyph).ok()
}

fn byte_range_to_glyphs(owners: &[OwnerRun], start: usize, end: usize) -> Option<Range<usize>> {
    let last_byte = end.checked_sub(1)?;
    let first = owner_at(owners, start)?;
    let last = owner_at(owners, last_byte)?.checked_add(1)?;
    Some(first..last)
}

fn encode_folded(c: char, buf: &mut [u8; 16]) -> usize {
    let single = match c {
        'I' | 'i' | '\u{130}' | '\u{131}' => Some('i'),
        'Σ' | 'σ' | 'ς' => Some('σ'),
        _ => None,
    };
    if let Some(fc) = single {
        return fc.encode_utf8(buf).len();
    }
    let mut len = 0usize;
    for fc in c.to_lowercase() {
        if let Some(dst) = buf.get_mut(len..) {
            len += fc.encode_utf8(dst).len();
        }
    }
    len
}

fn normalize_query(query: &str, case_sensitive: bool) -> String {
    let mut out = String::with_capacity(query.len());
    let mut pending_space = false;
    let mut fold_buf = [0u8; 16];
    for raw_c in query.chars() {
        if is_invisible(raw_c) {
            continue;
        }
        if let Some(lig) = ligature_str(raw_c) {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push_str(lig);
            continue;
        }
        if raw_c.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        if case_sensitive {
            out.push(raw_c);
        } else {
            let n = encode_folded(raw_c, &mut fold_buf);
            if let Ok(s) = std::str::from_utf8(&fold_buf[..n]) {
                out.push_str(s);
            }
        }
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() && (c.is_numeric() || !unspaced_script(c))
}

fn has_zws(zws: &[u32], byte_pos: usize) -> bool {
    !zws.is_empty() && u32::try_from(byte_pos).is_ok_and(|p| zws.binary_search(&p).is_ok())
}

fn is_whole_word(text: &str, zws: &[u32], start: usize, end: usize) -> bool {
    let left_ok = has_zws(zws, start) || !text.get(..start).and_then(|s| s.chars().next_back()).is_some_and(is_word_char);
    let right_ok = has_zws(zws, end) || !text.get(end..).and_then(|s| s.chars().next()).is_some_and(is_word_char);
    left_ok && right_ok
}

fn scan_str(src: Haystack<'_>, needle: &str, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
    if limit == 0 || needle.is_empty() || needle.len() > src.text.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut cursor = 0usize;
    let mut rejections = 0usize;
    while cursor.saturating_add(needle.len()) <= src.text.len() {
        let Some(slice) = src.text.get(cursor..) else { break };
        let Some(rel) = slice.find(needle) else { break };
        let start = cursor.saturating_add(rel);
        let end = start.saturating_add(needle.len());
        if !whole_words || is_whole_word(src.text, src.zws, start, end) {
            if let Some(range) = byte_range_to_glyphs(src.owners, start, end) {
                hits.push(range);
                if hits.len() == limit {
                    break;
                }
            }
            cursor = end;
            rejections = 0;
        } else {
            let step = src.text.get(start..).and_then(|s| s.chars().next()).map_or(1, char::len_utf8);
            cursor = start.saturating_add(step);
            rejections += 1;
            if rejections >= 16 && needle.len() > 16 {
                scan_str_kmp(src, cursor, needle, limit, &mut hits);
                break;
            }
        }
    }
    hits
}

fn byte_prefix_table(needle: &[u8]) -> Vec<usize> {
    let mut prefix = vec![0usize; needle.len()];
    let mut matched = 0usize;
    for (i, &b) in needle.iter().enumerate().skip(1) {
        while matched > 0 && needle.get(matched) != Some(&b) {
            matched = prefix.get(matched - 1).copied().unwrap_or_default();
        }
        if needle.get(matched) == Some(&b) {
            matched = matched.saturating_add(1);
        }
        if let Some(slot) = prefix.get_mut(i) {
            *slot = matched;
        }
    }
    prefix
}

fn scan_str_kmp(src: Haystack<'_>, start_cursor: usize, needle: &str, limit: usize, hits: &mut Vec<Range<usize>>) {
    let nbytes = needle.as_bytes();
    let prefix = byte_prefix_table(nbytes);
    let mut matched = 0usize;
    for (rel, &b) in src.text.as_bytes().get(start_cursor..).unwrap_or_default().iter().enumerate() {
        while matched > 0 && nbytes.get(matched) != Some(&b) {
            matched = prefix.get(matched - 1).copied().unwrap_or_default();
        }
        if nbytes.get(matched) == Some(&b) {
            matched = matched.saturating_add(1);
        }
        if matched != nbytes.len() {
            continue;
        }
        let end = start_cursor.saturating_add(rel).saturating_add(1);
        let start = end.saturating_sub(nbytes.len());
        if is_whole_word(src.text, src.zws, start, end) {
            if let Some(range) = byte_range_to_glyphs(src.owners, start, end) {
                hits.push(range);
                if hits.len() == limit {
                    break;
                }
            }
            matched = 0;
        } else {
            matched = prefix.last().copied().unwrap_or_default();
        }
    }
}

fn hyphen_byte(h: &HyphenBreak, use_folded: bool) -> usize {
    if use_folded { h.folded_hyphen_byte as usize } else { h.raw_hyphen_byte as usize }
}

fn hyphen_after(h: &HyphenBreak, use_folded: bool) -> usize {
    hyphen_byte(h, use_folded).saturating_add(usize::from(h.hyphen_len)).saturating_add(usize::from((h.flags & FLAG_DROPS_SPACE) != 0))
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Zero-false-negative check whether any hyphen edit in `hyphens` can change matches of `needle`
/// relative to `Written`. Checks tiny local windows around coalesced hyphen clusters.
fn hyphens_may_affect(text: &str, hyphens: &[HyphenBreak], use_folded: bool, needle: &str) -> bool {
    let span = needle.len();
    let double_span = span.saturating_mul(2);
    let mut scratch = String::new();
    let mut k = 0usize;
    while k < hyphens.len() {
        let cluster_start = k;
        let mut cluster_end_byte = hyphen_after(&hyphens[k], use_folded);
        k += 1;
        while let Some(next) = hyphens.get(k) {
            if hyphen_byte(next, use_folded) <= cluster_end_byte.saturating_add(double_span) {
                cluster_end_byte = hyphen_after(next, use_folded);
                k += 1;
            } else {
                break;
            }
        }
        let cluster = &hyphens[cluster_start..k];
        if cluster_matches_needle(text, cluster, use_folded, needle, &mut scratch) {
            return true;
        }
    }
    false
}

fn cluster_matches_needle(text: &str, cluster: &[HyphenBreak], use_folded: bool, needle: &str, scratch: &mut String) -> bool {
    let Some(first) = cluster.first() else { return false };
    let Some(last) = cluster.last() else { return false };
    let win_lo = floor_char_boundary(text, hyphen_byte(first, use_folded).saturating_sub(needle.len()));
    let win_hi = ceil_char_boundary(text, hyphen_after(last, use_folded).saturating_add(needle.len()).min(text.len()));

    if text.get(win_lo..win_hi).is_some_and(|w| w.contains(needle)) {
        return true;
    }
    if build_local_window(text, win_lo..win_hi, cluster, use_folded, Hyphen::Joined, scratch).contains(needle) {
        return true;
    }
    cluster.iter().any(|h| (h.flags & FLAG_DROPS_SPACE) != 0)
        && build_local_window(text, win_lo..win_hi, cluster, use_folded, Hyphen::Kept, scratch).contains(needle)
}

fn build_local_window<'a>(
    text: &str,
    win: Range<usize>,
    cluster: &[HyphenBreak],
    use_folded: bool,
    reading: Hyphen,
    scratch: &'a mut String,
) -> &'a str {
    scratch.clear();
    let mut pos = win.start;
    for h in cluster {
        let Some((del_start, del_end, _)) = hyphen_edit(h, use_folded, reading) else { continue };
        if pos < del_start
            && let Some(part) = text.get(pos..del_start)
        {
            scratch.push_str(part);
        }
        pos = del_end;
    }
    if pos < win.end
        && let Some(part) = text.get(pos..win.end)
    {
        scratch.push_str(part);
    }
    scratch.as_str()
}

/// Returns `(del_start, del_end, inject_zws_after)` for a single [`HyphenBreak`] in `reading`,
/// or `None` when `reading` leaves this break identical to `Written`.
fn hyphen_edit(h: &HyphenBreak, use_folded: bool, reading: Hyphen) -> Option<(usize, usize, bool)> {
    let hb = hyphen_byte(h, use_folded);
    let hlen = usize::from(h.hyphen_len);
    let drops_space = (h.flags & FLAG_DROPS_SPACE) != 0;
    let space_before_next = (h.flags & FLAG_SPACE_BEFORE_NEXT) != 0;
    let zws_after = (h.flags & FLAG_ZWS_AFTER_HYPHEN) != 0;
    let zws_before = (h.flags & FLAG_ZWS_BEFORE_HYPHEN) != 0;
    match reading {
        Hyphen::Joined => {
            let del_end = hb.saturating_add(hlen).saturating_add(usize::from(drops_space));
            let inject_zws = !space_before_next && (zws_before || zws_after);
            Some((hb, del_end, inject_zws))
        }
        Hyphen::Kept => {
            if !drops_space {
                return None;
            }
            let del_start = hb.saturating_add(hlen);
            Some((del_start, del_start.saturating_add(1), zws_after))
        }
    }
}

struct AltCursor {
    run_idx: usize,
    zws_idx: usize,
}

fn copy_slice_into(src: Haystack<'_>, dst: &mut OwnedHaystack, cur: &mut AltCursor, src_start: usize, src_end: usize) {
    if src_start >= src_end {
        return;
    }
    let Some(piece) = src.text.get(src_start..src_end) else { return };
    let dst_start = dst.text.len();
    let shift = src_start.saturating_sub(dst_start);
    dst.text.push_str(piece);

    while src.owners.get(cur.run_idx.saturating_add(1)).is_some_and(|n| (n.byte_start as usize) <= src_start) {
        cur.run_idx += 1;
    }
    let mut k = cur.run_idx;
    while let Some(&r) = src.owners.get(k) {
        let r_start = r.byte_start as usize;
        if r_start >= src_end {
            break;
        }
        let r_end = src.owners.get(k + 1).map_or(src.text.len(), |n| n.byte_start as usize);
        let seg_start = r_start.max(src_start);
        let seg_end = r_end.min(src_end);
        if seg_start < seg_end {
            let seg_glyph = if r.stride == 0 { r.glyph } else { r.glyph.saturating_add(((seg_start - r_start) as u32) / u32::from(r.stride)) };
            if let Ok(bs) = u32::try_from(seg_start.saturating_sub(shift)) {
                dst.owners.push(OwnerRun { byte_start: bs, glyph: seg_glyph, stride: r.stride });
            }
        }
        if r_end <= src_end {
            cur.run_idx = k + 1;
            k += 1;
        } else {
            break;
        }
    }

    while src.zws.get(cur.zws_idx).is_some_and(|&z| (z as usize) < src_start) {
        cur.zws_idx += 1;
    }
    while let Some(&z) = src.zws.get(cur.zws_idx) {
        let zu = z as usize;
        if zu >= src_end {
            break;
        }
        if let Ok(shifted) = u32::try_from(zu.saturating_sub(shift))
            && dst.zws.last() != Some(&shifted)
        {
            dst.zws.push(shifted);
        }
        cur.zws_idx += 1;
    }
}

fn build_alt_reading(src: Haystack<'_>, hyphens: &[HyphenBreak], use_folded: bool, reading: Hyphen) -> OwnedHaystack {
    let mut dst = OwnedHaystack {
        text: String::with_capacity(src.text.len()),
        owners: Vec::with_capacity(src.owners.len().saturating_add(hyphens.len())),
        zws: Vec::with_capacity(src.zws.len().saturating_add(hyphens.len())),
    };
    let mut cur = AltCursor { run_idx: 0, zws_idx: 0 };
    let mut pos = 0usize;
    for h in hyphens {
        let Some((del_start, del_end, inject_zws)) = hyphen_edit(h, use_folded, reading) else { continue };
        copy_slice_into(src, &mut dst, &mut cur, pos, del_start);
        if inject_zws
            && let Ok(zpos) = u32::try_from(dst.text.len())
            && dst.zws.last() != Some(&zpos)
        {
            dst.zws.push(zpos);
        }
        pos = del_end;
    }
    copy_slice_into(src, &mut dst, &mut cur, pos, src.text.len());
    dst
}

fn merge_readings(readings: [Vec<Range<usize>>; 3], limit: usize) -> Vec<Range<usize>> {
    let mut hits: Vec<(Range<usize>, usize)> = Vec::new();
    for (r, found) in readings.into_iter().enumerate() {
        hits.extend(found.into_iter().map(|hit| (hit, r)));
    }
    // Each reading's hits are in order and apart in its characters, though two can share a glyph
    // ("f" twice in an "ffi" glyph); they are all kept. Across readings, the earliest start wins
    // (the longer on a tie): a hit is left out where it overlaps one kept from another reading.
    // The sort is stable, so the earlier reading wins an exact tie.
    hits.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));
    let mut ends = [0usize; 3];
    let mut kept: Vec<Range<usize>> = Vec::new();
    for (hit, r) in hits {
        if ends.iter().enumerate().all(|(other, &end)| other == r || hit.start >= end) {
            if let Some(end) = ends.get_mut(r) {
                *end = (*end).max(hit.end);
            }
            kept.push(hit);
            if kept.len() == limit {
                break;
            }
        }
    }
    kept
}

/// A visible hyphen that can divide a word at a line end: HYPHEN-MINUS and HYPHEN. A SOFT HYPHEN
/// (ISO 32000-2 §14.8.2.3) is invisible instead: find skips it, and a line that ends in one runs on.
fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}')
}

/// Whether a line break separates glyph `i` from the glyph before it.
fn breaks_before(page: &PageText, i: usize) -> bool {
    i.checked_sub(1).and_then(|previous| page.line_of.get(previous)).zip(page.line_of.get(i)).is_some_and(|(a, b)| a != b)
}

/// Whether glyph `i` ends its line with a hyphen that follows a letter of its word, and the next
/// line starts with a letter. Invisible characters find skips are passed over on both sides.
fn glyph_divides(page: &PageText, i: usize) -> bool {
    let Some(glyph) = page.glyphs.get(i) else { return false };
    let mut back = glyph.text.chars().rev().filter(|&c| !is_invisible(c));
    if !back.next().is_some_and(is_hyphen) {
        return false;
    }
    let before = match back.next() {
        Some(c) => Some(c),
        // A hyphen glyph of its own: the letter is the end of the glyph before, on its line with no word gap.
        None if !page.space_before.get(i).copied().unwrap_or(false) && !breaks_before(page, i) => {
            i.checked_sub(1).and_then(|p| page.glyphs.get(p)).and_then(|g| g.text.chars().rev().find(|&c| !is_invisible(c)))
        }
        None => None,
    };
    let Some(next) = i.checked_add(1) else { return false };
    before.is_some_and(char::is_alphabetic)
        && breaks_before(page, next)
        && page.glyphs.get(next).and_then(|g| g.text.chars().find(|&c| !is_invisible(c))).is_some_and(char::is_alphabetic)
}

/// [`super::find_in_text`]: the same search over a string (find and replace matches a paragraph's
/// text with it), as the byte ranges of the characters each hit covers. Hyphenated line ends do
/// not arise in a string, so there is the one reading.
pub(super) fn find_in_text(text: &str, query: &str, sensitive: bool, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
    if limit == 0 {
        return Vec::new();
    }
    let fold = |s: &str| if sensitive { ligature_letters(s.to_owned()) } else { fold_case(&ligature_letters(s.to_owned())) };
    let query: String = fold(query).chars().filter(|&c| !is_invisible(c)).collect();
    let needle: Vec<char> = query.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    // Each character is owned by its index in the string, turned back into bytes at the end.
    let mut chars: Vec<(char, usize)> = Vec::new();
    let mut zero_width_space: Vec<bool> = Vec::new();
    let mut pending_zero_width_space = false;
    for (index, (_, c)) in text.char_indices().enumerate() {
        for c in fold(c.encode_utf8(&mut [0; 4])).chars() {
            if is_invisible(c) {
                pending_zero_width_space |= c == '\u{200B}';
                continue;
            }
            let c = if c.is_whitespace() { ' ' } else { c };
            if c != ' ' || chars.last().is_none_or(|last| last.0 != ' ') {
                chars.push((c, index));
                zero_width_space.push(pending_zero_width_space && c != ' ');
                pending_zero_width_space = false;
            }
        }
    }
    let starts: Vec<usize> = text.char_indices().map(|(at, _)| at).chain(std::iter::once(text.len())).collect();
    search_chars(&chars, &zero_width_space, &needle, &prefix_table(&needle), whole_words, limit)
        .into_iter()
        .filter_map(|hit| Some(*starts.get(hit.start)?..*starts.get(hit.end)?))
        .collect()
}

/// [`super::query_of_lines`]: `text`'s lines on one line, each break read as search reads it.
pub(super) fn query_of_lines(text: &str) -> String {
    let mut query = String::new();
    for line in text.lines().map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|line| !line.is_empty()) {
        if !query.is_empty() {
            let last = query.chars().rev().find(|&c| c == '\u{AD}' || !is_invisible(c));
            let first = line.chars().find(|&c| !is_invisible(c));
            // A soft hyphen is where a word may divide, so its line runs on; and a line of Chinese
            // or Japanese runs on to the next with no word break between them.
            if last != Some('\u{AD}') && !(last.is_some_and(unspaced) && first.is_some_and(unspaced)) {
                query.push(' ');
            }
        }
        query.push_str(&line);
    }
    query
}

/// KMP reuses a matched prefix instead of comparing a long query again at every position.
fn prefix_table(needle: &[char]) -> Vec<usize> {
    let mut prefix = vec![0; needle.len()];
    let mut matched = 0;
    for (i, &c) in needle.iter().enumerate().skip(1) {
        matched = advance(needle, &prefix, matched, c);
        if let Some(slot) = prefix.get_mut(i) {
            *slot = matched;
        }
    }
    prefix
}

/// Non-overlapping hits of `needle` (with its KMP `prefix` table) in `chars`, as owner ranges.
fn search_chars(
    chars: &[(char, usize)],
    zero_width_space: &[bool],
    needle: &[char],
    prefix: &[usize],
    whole_words: bool,
    limit: usize,
) -> Vec<Range<usize>> {
    if needle.len() > chars.len() {
        return Vec::new();
    }
    let mut matched = 0;
    let word = |i: Option<usize>| i.and_then(|i| chars.get(i)).is_some_and(|c| is_word_char(c.0));
    let after_break = |i: usize| zero_width_space.get(i).copied().unwrap_or(false);
    let mut hits = Vec::new();
    for (i, &(c, owner)) in chars.iter().enumerate() {
        matched = advance(needle, prefix, matched, c);
        if matched != needle.len() {
            continue;
        }
        let end = i.saturating_add(1);
        let start = end.saturating_sub(needle.len());
        let bounded = !whole_words || ((after_break(start) || !word(start.checked_sub(1))) && (after_break(end) || !word(Some(end))));
        if bounded {
            if let Some((_, first)) = chars.get(start)
                && let Some(last) = owner.checked_add(1)
            {
                hits.push(*first..last);
                if hits.len() == limit {
                    break;
                }
            }
            matched = 0;
        } else {
            matched = prefix.last().copied().unwrap_or_default();
        }
    }
    hits
}

/// A character that draws nothing inside a word and only tells layout where a line may break or
/// letters may join: SOFT HYPHEN, ZERO WIDTH SPACE, ZERO WIDTH NON-JOINER and JOINER, WORD JOINER
/// and ZERO WIDTH NO-BREAK SPACE.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
}

/// A variation selector (VS1-VS16 and VS17-VS256): it picks a variant glyph of the character
/// before it and is no character of its own.
fn is_variation_selector(c: char) -> bool {
    matches!(c as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

/// Whether `c` is set solid, with no spaces between words, in text that a line break may divide
/// anywhere.
fn unspaced(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FFF
        | 0x3001..=0x303E
        | 0x3041..=0x30FF
        | 0x3105..=0x312F
        | 0x3190..=0x31FF
        | 0x3200..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
        | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF60 | 0xFFE0..=0xFFE6
        | 0xFF61..=0xFF9F
        | 0x16FE0..=0x16FFF | 0x1AFF0..=0x1B2FF
        | 0x20000..=0x3FFFD
    ) && !matches!(c as u32, 0x3200..=0x321E | 0x3260..=0x327E)
}

/// Whether glyph `i` starts the line that the text of glyph `i - 1` runs on to.
fn wraps(page: &PageText, i: usize) -> bool {
    let Some(end) = i.checked_sub(1) else { return false };
    let visible = |k: &usize| page.glyphs.get(*k).is_some_and(|g| g.text.chars().any(|c| !is_invisible(c) && !is_variation_selector(c)));
    let same_line = |k: &usize, of: usize| page.line_of.get(*k).is_some() && page.line_of.get(*k) == page.line_of.get(of);
    let before = (0..=end).rev().take_while(|k| same_line(k, end)).find(visible).unwrap_or(end);
    let after = (i..page.glyphs.len()).take_while(|k| same_line(k, i)).find(visible).unwrap_or(i);
    let Some((before, after)) = page.glyphs.get(before).zip(page.glyphs.get(after)) else { return false };
    let same_flow = before.direction[0] * after.direction[0] + before.direction[1] * after.direction[1] > 0.99;
    let centre = |q: &[[f32; 2]; 4]| [q.iter().map(|p| p[0]).sum::<f32>() / 4.0, q.iter().map(|p| p[1]).sum::<f32>() / 4.0];
    let (a, b) = (centre(&before.quad), centre(&after.quad));
    let [dx, dy] = before.direction;
    let across = (b[0] - a[0]) * -dy + (b[1] - a[1]) * dx;
    let along = (b[0] - a[0]) * dx + (b[1] - a[1]) * dy;
    let [near, far] = [before.quad[0], before.quad[3]];
    let height = (near[0] - far[0]).hypot(near[1] - far[1]);
    same_flow && across > height * 0.5 && across <= height * 3.0 && along < height * 0.5
}

/// The first visible character on the line that glyph `i` starts, skipping invisible characters.
fn first_visible(page: &PageText, i: usize) -> Option<char> {
    let line = page.line_of.get(i)?;
    page.glyphs.iter().zip(&page.line_of).skip(i).take_while(|(_, l)| *l == line).flat_map(|(g, _)| g.text.chars()).find(|&c| !is_invisible(c))
}

/// Extend a prefix, falling back through strictly shorter proper prefixes on a mismatch.
fn advance(needle: &[char], prefix: &[usize], mut matched: usize, c: char) -> usize {
    while matched > 0 && needle.get(matched) != Some(&c) {
        matched = prefix.get(matched - 1).copied().unwrap_or_default();
    }
    if needle.get(matched) == Some(&c) { matched.saturating_add(1) } else { 0 }
}

/// Whether `c` is a letter of a script written without spaces between words.
fn unspaced_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0E00..=0x0EFF
        | 0x0F00..=0x0FFF
        | 0x1000..=0x109F
        | 0x1780..=0x17FF
        | 0x2E80..=0x2FDF
        | 0x3005..=0x3007
        | 0x3031..=0x3035
        | 0x303B..=0x303C
        | 0x3040..=0x30FF
        | 0x3100..=0x312F
        | 0x31A0..=0x31BF
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA9E0..=0xA9FF
        | 0xAA60..=0xAA7F
        | 0xF900..=0xFAFF
        | 0xFF66..=0xFF9F
        | 0x1AFF0..=0x1B16F
        | 0x20000..=0x3FFFF
    )
}

#[cfg(test)]
mod search_page_tests {
    use super::{
        Hyphen, SearchPage, breaks_before, first_visible, is_hyphen, is_invisible, is_variation_selector, prefix_table, search_chars, unspaced, wraps,
    };
    use crate::text::device::ligature_letters;
    use crate::text::{PageText, TextGlyph, fold_case};
    use std::ops::Range;

    fn make_glyph(s: &str, x: f32, y: f32) -> TextGlyph {
        TextGlyph {
            text: s.into(),
            rect: [x, y, x + 10.0, y + 10.0],
            quad: [[x, y + 10.0], [x + 10.0, y + 10.0], [x + 10.0, y], [x, y]],
            direction: [1.0, 0.0],
        }
    }

    fn ref_last_kept(page: &PageText, i: usize) -> Option<char> {
        let end = i.checked_sub(1)?;
        let line = page.line_of.get(end)?;
        (0..=end)
            .rev()
            .take_while(|&k| page.line_of.get(k) == Some(line))
            .filter_map(|k| page.glyphs.get(k))
            .flat_map(|g| g.text.chars().rev())
            .find(|&c| c == '\u{AD}' || !is_invisible(c))
    }

    fn ref_divided(page: &PageText, texts: &[String]) -> Vec<bool> {
        (0..texts.len())
            .map(|i| {
                let mut back = texts[i].chars().rev().filter(|&c| !is_invisible(c));
                if !back.next().is_some_and(is_hyphen) {
                    return false;
                }
                let before = match back.next() {
                    Some(c) => Some(c),
                    None if !page.space_before.get(i).copied().unwrap_or(false) && !breaks_before(page, i) => {
                        i.checked_sub(1).and_then(|p| texts.get(p)).and_then(|t| t.chars().rev().find(|&c| !is_invisible(c)))
                    }
                    None => None,
                };
                before.is_some_and(char::is_alphabetic)
                    && breaks_before(page, i + 1)
                    && texts.get(i + 1).and_then(|t| t.chars().find(|&c| !is_invisible(c))).is_some_and(char::is_alphabetic)
            })
            .collect()
    }

    fn ref_reading_chars(page: &PageText, texts: &[String], divided: &[bool], reading: Option<Hyphen>) -> (Vec<(char, usize)>, Vec<bool>) {
        let mut chars: Vec<(char, usize)> = Vec::new();
        let mut zws: Vec<bool> = Vec::new();
        let mut pending_zws = false;
        let mut last_base: Option<char> = None;
        for (i, text) in texts.iter().enumerate() {
            let lb = breaks_before(page, i);
            let soft = lb && ref_last_kept(page, i) == Some('\u{AD}');
            let cjk = lb && last_base.is_some_and(unspaced) && first_visible(page, i).is_some_and(unspaced) && wraps(page, i);
            let after_div = reading.is_some() && i > 0 && divided[i - 1];
            let gap = page.space_before.get(i).copied().unwrap_or(false) || (lb && !(cjk || soft || after_div));
            if i > 0 && gap && chars.last().is_some_and(|c| c.0 != ' ') {
                chars.push((' ', i));
                last_base = Some(' ');
                zws.push(false);
                pending_zws = false;
            }
            let dropped = if reading == Some(Hyphen::Joined) && divided[i] {
                text.char_indices().rev().find(|&(_, c)| !is_invisible(c)).map(|(at, _)| at)
            } else {
                None
            };
            for (at, c) in text.char_indices() {
                if is_invisible(c) {
                    pending_zws |= c == '\u{200B}';
                    continue;
                }
                if Some(at) == dropped {
                    continue;
                }
                let c = if c.is_whitespace() { ' ' } else { c };
                if c != ' ' || chars.last().is_none_or(|last| last.0 != ' ') {
                    chars.push((c, i));
                    if !is_variation_selector(c) {
                        last_base = Some(c);
                    }
                    zws.push(pending_zws && c != ' ');
                    pending_zws = false;
                }
            }
        }
        (chars, zws)
    }

    /// Reference multi-reading character-by-character KMP oracle (mirrors the original algorithm).
    fn reference_find(page: &PageText, query: &str, sensitive: bool, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
        if limit == 0 {
            return Vec::new();
        }
        let fold = |s: &str| if sensitive { ligature_letters(s.to_owned()) } else { fold_case(&ligature_letters(s.to_owned())) };
        let q: String = fold(query).chars().filter(|&c| !is_invisible(c)).collect();
        let needle: Vec<char> = q.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let texts: Vec<String> = page.glyphs.iter().map(|g| fold(&g.text)).collect();
        let divided = ref_divided(page, &texts);
        let readings: &[Option<Hyphen>] = if divided.contains(&true) { &[None, Some(Hyphen::Joined), Some(Hyphen::Kept)] } else { &[None] };
        let prefix = prefix_table(&needle);
        let mut found: [Vec<Range<usize>>; 3] = Default::default();
        for (r, &reading) in readings.iter().enumerate() {
            let (chars, zws) = ref_reading_chars(page, &texts, &divided, reading);
            found[r] = search_chars(&chars, &zws, &needle, &prefix, whole_words, limit);
        }
        if readings.len() == 1 {
            return std::mem::take(&mut found[0]);
        }
        super::merge_readings(found, limit)
    }

    #[test]
    fn search_page_matches_reference_on_targeted_unicode_and_hyphen_cases() {
        let mut glyphs = Vec::new();
        let mut line_of = Vec::new();
        let mut space_before = Vec::new();
        // Mix ligatures, Turkish İ/ı, Greek Σ/σ/ς, CJK wrap, ZWS, soft hyphen, and hyphen phase shifts.
        let lines: &[&[(&str, bool)]] = &[
            &[
                ("o", false),
                ("\u{FB03}", false),
                ("c", false),
                ("e", false),
                ("İ", true),
                ("S", false),
                ("T", false),
                ("A", false),
                ("N", false),
                ("B", false),
                ("U", false),
                ("L", false),
            ],
            &[
                ("ı", false),
                ("r", false),
                ("m", false),
                ("a", false),
                ("k", false),
                ("Κ", true),
                ("Ό", false),
                ("Σ", false),
                ("Μ", false),
                ("Ο", false),
                ("Σ", false),
                (" ", false),
                ("a", false),
                ("-", false),
            ],
            &[
                ("a", false),
                ("a", false),
                ("a", false),
                (" ", false),
                ("e", false),
                ("x", false),
                ("a", false),
                ("m", false),
                ("\u{2010}\u{200B}", false),
            ],
            &[("p", false), ("l", false), ("e", false), (" ", false), ("M", false), ("i", false), ("t", false), ("\u{AD}", false)],
            &[("a", false), ("r", false), ("b", false), ("e", false), ("i", false), ("t", false), (" ", false), ("検", false), ("知", false)],
            &[("機", false), ("構", false), (" ", false), ("สวัสดี", false), ("\u{200B}", false), ("ครับ", false)],
        ];
        for (li, row) in lines.iter().enumerate() {
            for (ci, &(s, sp)) in row.iter().enumerate() {
                glyphs.push(make_glyph(s, 10.0 + ci as f32 * 10.0, 10.0 + li as f32 * 15.0));
                line_of.push(li as u32);
                space_before.push(sp);
            }
        }
        let page = PageText::new(glyphs, line_of, space_before, false);
        let sp = SearchPage::from_page_text(&page);
        let queries = [
            "office",
            "OFFICE",
            "fi",
            "istanbul",
            "İSTANBUL",
            "ırmak",
            "κόσμος",
            "σ",
            "ς",
            "aa",
            "aaa",
            "example",
            "exam\u{2010}ple",
            "exam\u{2010} ple",
            "ple",
            "Mitarbeit",
            "検知機構",
            "検知 機構",
            "ครับ",
            "สวัสดี",
            "สวัสดีครับ",
        ];
        for q in queries {
            for sensitive in [false, true] {
                for whole in [false, true] {
                    for limit in [0, 1, 2, usize::MAX] {
                        assert_eq!(
                            sp.find_opts(q, sensitive, whole, limit),
                            reference_find(&page, q, sensitive, whole, limit),
                            "query={q:?} sensitive={sensitive} whole={whole} limit={limit}"
                        );
                    }
                }
            }
        }
        // Compactness & snippet extraction without PageText.
        assert!(sp.heap_bytes() < 4096);
        let hits = sp.find_opts("example", false, true, usize::MAX);
        assert_eq!(hits.len(), 1);
        let snip = sp.snippet(&hits[0], 24);
        assert!(snip.contains("exam") && snip.contains("ple"), "{snip:?}");
        let (_, hit_text, _) = sp.snippet_parts(&hits[0], 8);
        assert!(hit_text.contains("exam") && hit_text.contains("ple"), "{hit_text:?}");
    }

    #[test]
    fn search_page_matches_reference_on_randomized_stress_cases() {
        let alphabet = [
            "a",
            "b",
            " ",
            "-",
            "İ",
            "ı",
            "ς",
            "Σ",
            "Ⱥ",
            "\t",
            "ffi",
            "\u{FB01}",
            "",
            "界",
            "ก",
            "한",
            "\u{AD}",
            "a\u{200B}",
            "\u{200B}-",
            "-\u{200B}",
            "-\u{AD}",
            "\u{2010}",
            "1",
            "A",
            "B",
        ];
        let mut seed = 0x5eed_cafe_1234_5678u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as usize
        };
        for case in 0..500 {
            let len = 8 + case % 48;
            let mut glyphs = Vec::with_capacity(len);
            let mut line_of = Vec::with_capacity(len);
            let mut space_before = Vec::with_capacity(len);
            let mut line = 0u32;
            let mut col = 0usize;
            for i in 0..len {
                if i > 0 && next().is_multiple_of(7) {
                    line += 1;
                    col = 0;
                }
                let s = alphabet[next() % alphabet.len()];
                glyphs.push(make_glyph(s, 10.0 + col as f32 * 10.0, 10.0 + line as f32 * 15.0));
                line_of.push(line);
                space_before.push(i > 0 && next().is_multiple_of(9));
                col += 1;
            }
            let page = PageText::new(glyphs, line_of, space_before, false);
            let sp = SearchPage::from_page_text(&page);
            let qlen = 1 + case % 7;
            let query: String = if case.is_multiple_of(2) {
                let start = next() % len;
                page.glyphs.iter().skip(start).take(qlen).map(|g| g.text.as_str()).collect()
            } else {
                (0..qlen).map(|_| alphabet[next() % alphabet.len()]).collect()
            };
            for sensitive in [false, true] {
                for whole in [false, true] {
                    for limit in [0, 1, 2, usize::MAX] {
                        assert_eq!(
                            sp.find_opts(&query, sensitive, whole, limit),
                            reference_find(&page, &query, sensitive, whole, limit),
                            "case={case} query={query:?} sensitive={sensitive} whole={whole} limit={limit}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn adversarial_whole_words_repeated_prefix_stays_linear_and_exact() {
        let mut glyphs = Vec::with_capacity(4098);
        glyphs.push(make_glyph("x", 0.0, 0.0));
        for i in 0..4096 {
            glyphs.push(make_glyph("a", (i + 1) as f32 * 6.0, 0.0));
        }
        glyphs.push(make_glyph("y", 4097.0 * 6.0, 0.0));
        let n = glyphs.len();
        let page = PageText::new(glyphs, vec![0; n], vec![false; n], false);
        let sp = SearchPage::from_page_text(&page);
        let needle = "a".repeat(2000);
        assert!(sp.find_opts(&needle, true, true, usize::MAX).is_empty());
        assert_eq!(sp.find_opts(&needle, true, false, usize::MAX), vec![1..2001, 2001..4001]);
    }
}
