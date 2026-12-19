//! The matches of a search across the pages of a document.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::{Bound, Range};
use std::sync::OnceLock;

/// One page's matches, as `FindPattern::find_page` finds them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageMatches {
    /// The char ranges, in order, at most the search's limit.
    pub ranges: Vec<Range<usize>>,
    /// The page has more matches than the limit allowed.
    pub limit_reached: bool,
}

impl From<Vec<Range<usize>>> for PageMatches {
    fn from(ranges: Vec<Range<usize>>) -> Self {
        PageMatches { ranges, limit_reached: false }
    }
}

/// One match: the page (or story) it is on, by the app's index, and its char range there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindMatch {
    /// The page (or story) index the app gave.
    pub page: usize,
    /// Char range of the match on that page.
    pub range: Range<usize>,
}

/// Summary of mutations applied during a batch update, used to reconcile the current match and
/// cached ordinal once at the end.
struct BatchDelta {
    prev_loc: Option<(usize, usize)>,
    added_before: usize,
    removed_before: usize,
    cur_page_touched: bool,
}

/// The matches of a search across a document, in document order, and the current one.
///
/// Pages report their text as it becomes available (PdfCraft extracts text in the background):
/// [`set_page`](Self::set_page) replaces one page's matches in O(log P) and keeps the current
/// match where it was. Until the user picks a match or moves the view, the current match follows
/// the page the search started from (Acrobat): a page that arrives late may still supply an
/// earlier match.
#[derive(Default)]
pub struct FindMatches {
    /// Non-empty per-page match lists, each stably sorted by `range.start`.
    by_page: BTreeMap<usize, Vec<FindMatch>>,
    /// Total number of matches across all pages.
    total: usize,
    /// Current match as `(page, index_within_page)`.
    current_loc: Option<(usize, usize)>,
    /// Lazily cached flat ordinal index of `current_loc` (`0..total`), updated in O(1) when
    /// stepping or when pages outside `current_loc` change.
    current_ordinal: OnceLock<usize>,
    /// The page the search started from, while the current match is chosen automatically.
    from: Option<usize>,
    /// The user ended automatic following (picked a match, navigated, scrolled).
    follow_ended: bool,
    /// The pages that had more matches than the limit.
    limited: BTreeSet<usize>,
    /// Lazily materialized flat slice for [`matches`](Self::matches); cleared on mutation.
    flat_cache: OnceLock<Vec<FindMatch>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FindMatches>();
};

impl Clone for FindMatches {
    fn clone(&self) -> Self {
        let current_ordinal = OnceLock::new();
        if let Some(&ord) = self.current_ordinal.get() {
            let _ = current_ordinal.set(ord);
        }
        Self {
            by_page: self.by_page.clone(),
            total: self.total,
            current_loc: self.current_loc,
            current_ordinal,
            from: self.from,
            follow_ended: self.follow_ended,
            limited: self.limited.clone(),
            flat_cache: OnceLock::new(),
        }
    }
}

impl fmt::Debug for FindMatches {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FindMatches")
            .field("by_page", &self.by_page)
            .field("total", &self.total)
            .field("current_loc", &self.current_loc)
            .field("from", &self.from)
            .field("follow_ended", &self.follow_ended)
            .field("limited", &self.limited)
            .finish()
    }
}

impl PartialEq for FindMatches {
    fn eq(&self, other: &Self) -> bool {
        self.by_page == other.by_page
            && self.total == other.total
            && self.current_loc == other.current_loc
            && self.from == other.from
            && self.follow_ended == other.follow_ended
            && self.limited == other.limited
    }
}

impl Eq for FindMatches {}

impl FindMatches {
    /// No matches; a new search starts from page `from`.
    pub fn new(from: usize) -> Self {
        FindMatches { from: Some(from), ..Self::default() }
    }

    /// The page the search started from, so a refined query restarts from it.
    #[must_use]
    pub fn from(&self) -> Option<usize> {
        self.from
    }

    /// Every match found, in document order. Materialized lazily on first call after a mutation.
    pub fn matches(&self) -> &[FindMatch] {
        self.flat_cache.get_or_init(|| {
            let mut flat = Vec::with_capacity(self.total);
            for page_matches in self.by_page.values() {
                flat.extend_from_slice(page_matches);
            }
            flat
        })
    }

    /// The matches on `page`, in order, in O(log P) with zero allocations.
    pub fn page_matches(&self, page: usize) -> &[FindMatch] {
        self.by_page.get(&page).map_or(&[], Vec::as_slice)
    }

    /// Every page that has at least one match, in ascending page order.
    pub fn pages_with_matches(&self) -> impl Iterator<Item = (usize, &[FindMatch])> {
        self.by_page.iter().map(|(&page, matches)| (page, matches.as_slice()))
    }

    /// The number of matches.
    pub fn len(&self) -> usize {
        self.total
    }

    /// Whether there are no matches.
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// The current match's index, for "3 of 12".
    pub fn current(&self) -> Option<usize> {
        let (page, idx) = self.current_loc?;
        Some(*self.current_ordinal.get_or_init(|| self.ordinal_of(page, idx)))
    }

    /// The current match, if one is chosen.
    pub fn current_match(&self) -> Option<&FindMatch> {
        let (page, idx) = self.current_loc?;
        self.by_page.get(&page)?.get(idx)
    }

    /// Replace page `page`'s matches with `found` (ranges sorted by start; a plain `Vec` of ranges
    /// has not reached the limit, `FindPattern::find_page` says). The current match stays on
    /// the same page and range when it is still there; while following, the current match becomes
    /// the first at or after the search's start page. Returns whether the current match changed,
    /// so the app scrolls to it (only while following: a match the user already moved away from
    /// is listed, never revealed).
    // pdfcraft: crates/ui-egui/src/canvas/find.rs:120 `refresh_find_page`, :54 `Find::follow_page`.
    pub fn set_page(&mut self, page: usize, found: impl Into<PageMatches>) -> bool {
        self.set_pages_batch(std::iter::once((page, found.into())))
    }

    /// Replace a batch of pages' matches in O(B log P) and update the current match once at the
    /// end. Returns whether the current match changed while following (same semantics as
    /// [`set_page`](Self::set_page)).
    pub fn set_pages_batch<P: Into<PageMatches>>(&mut self, batch: impl IntoIterator<Item = (usize, P)>) -> bool {
        let mut delta = BatchDelta { prev_loc: self.current_loc, added_before: 0, removed_before: 0, cur_page_touched: false };
        let mut previous: Option<Option<FindMatch>> = None;

        for (page, found) in batch {
            let found = found.into();
            if self.is_noop_page(page, &found) {
                continue;
            }
            if previous.is_none() {
                previous = Some(self.current_match().cloned());
            }
            self.apply_page_change(page, found, &mut delta);
        }

        let Some(previous) = previous else {
            return false;
        };
        self.flat_cache.take();
        self.reconcile_current(delta, previous.as_ref())
    }

    /// Whether a page had more matches than the limit, so the count is a lower bound.
    pub fn limit_reached(&self) -> bool {
        !self.limited.is_empty()
    }

    /// The first match at or after `page`, or the first match when none follows: a search wraps
    /// round the document.
    // pdfcraft: crates/ui-egui/src/canvas/find.rs:45 `Find::first_at_or_after`.
    pub fn first_at_or_after(&self, page: usize) -> Option<usize> {
        if self.total == 0 {
            return None;
        }
        match self.by_page.range(page..).next() {
            Some((&found_page, _)) => Some(self.ordinal_of(found_page, 0)),
            None => Some(0),
        }
    }

    /// Next (or with `back` the previous) match, wrapping round; the user's choice, so following
    /// ends. `None` without matches.
    pub fn step(&mut self, back: bool) -> Option<&FindMatch> {
        if self.total == 0 {
            return None;
        }
        let next_loc = if back { self.step_backward() } else { self.step_forward() }?;
        self.current_loc = Some(next_loc);
        self.stop_following();
        self.current_match()
    }

    /// The user moved the view (page box, thumbnails, outline, scrolling): following ends, and a
    /// page that arrives later no longer moves the current match.
    pub fn stop_following(&mut self) {
        self.from = None;
        self.follow_ended = true;
    }

    /// The user picked match `index` (Search panel row); following ends.
    pub fn pick(&mut self, index: usize) {
        if index < self.total
            && let Some(loc) = self.loc_of(index)
        {
            self.current_loc = Some(loc);
            self.set_cached_ordinal(index);
        }
        self.stop_following();
    }

    fn is_noop_page(&self, page: usize, found: &PageMatches) -> bool {
        found.ranges.is_empty() && !found.limit_reached && !self.by_page.contains_key(&page) && !self.limited.contains(&page)
    }

    fn apply_page_change(&mut self, page: usize, found: PageMatches, delta: &mut BatchDelta) {
        let PageMatches { ranges, limit_reached } = found;
        if limit_reached {
            self.limited.insert(page);
        } else {
            self.limited.remove(&page);
        }
        let (old_len, new_len) = self.replace_page_matches(page, ranges);
        if let Some((cur_page, _)) = delta.prev_loc {
            match page.cmp(&cur_page) {
                Ordering::Less => {
                    delta.removed_before += old_len;
                    delta.added_before += new_len;
                }
                Ordering::Equal => delta.cur_page_touched = true,
                Ordering::Greater => {}
            }
        }
    }

    fn replace_page_matches(&mut self, page: usize, ranges: Vec<Range<usize>>) -> (usize, usize) {
        let old_len = self.by_page.remove(&page).map_or(0, |v| v.len());
        let new_len = ranges.len();
        if !ranges.is_empty() {
            let mut page_matches: Vec<FindMatch> = ranges.into_iter().map(|range| FindMatch { page, range }).collect();
            if !page_matches.is_sorted_by_key(|m| m.range.start) {
                page_matches.sort_by_key(|m| m.range.start);
            }
            self.by_page.insert(page, page_matches);
        }
        self.total = self.total.saturating_sub(old_len).saturating_add(new_len);
        (old_len, new_len)
    }

    fn reconcile_current(&mut self, delta: BatchDelta, previous: Option<&FindMatch>) -> bool {
        if let Some(from) = self.from.filter(|_| !self.follow_ended) {
            let new_loc = self.first_loc_at_or_after(from);
            if new_loc == delta.prev_loc && new_loc.is_some() {
                self.adjust_cached_ordinal(delta.added_before, delta.removed_before);
            } else {
                self.current_loc = new_loc;
                self.current_ordinal.take();
            }
            return self.current_match() != previous;
        }

        // A match the user picked keeps its identity; without one, the list's first is current
        // without the view moving.
        if let Some(prev) = previous {
            if !delta.cur_page_touched {
                self.adjust_cached_ordinal(delta.added_before, delta.removed_before);
            } else if let Some(new_idx) = self.by_page.get(&prev.page).and_then(|ms| ms.iter().position(|m| m == prev)) {
                let old_idx = delta.prev_loc.map_or(0, |(_, i)| i);
                self.current_loc = Some((prev.page, new_idx));
                self.adjust_cached_ordinal(delta.added_before, delta.removed_before);
                self.adjust_cached_ordinal(new_idx, old_idx);
            } else {
                self.set_current_to_first();
            }
        } else {
            self.set_current_to_first();
        }
        false
    }

    fn first_loc_at_or_after(&self, page: usize) -> Option<(usize, usize)> {
        self.by_page.range(page..).next().or_else(|| self.by_page.first_key_value()).map(|(&p, _)| (p, 0))
    }

    fn set_current_to_first(&mut self) {
        self.current_loc = self.first_loc_at_or_after(0);
        self.current_ordinal.take();
        if self.current_loc.is_some() {
            let _ = self.current_ordinal.set(0);
        }
    }

    fn ordinal_of(&self, page: usize, idx: usize) -> usize {
        self.by_page.range(..page).map(|(_, ms)| ms.len()).sum::<usize>() + idx
    }

    fn loc_of(&self, mut remaining: usize) -> Option<(usize, usize)> {
        for (&page, page_matches) in &self.by_page {
            if remaining < page_matches.len() {
                return Some((page, remaining));
            }
            remaining -= page_matches.len();
        }
        None
    }

    fn set_cached_ordinal(&mut self, ordinal: usize) {
        if let Some(slot) = self.current_ordinal.get_mut() {
            *slot = ordinal;
        } else {
            let _ = self.current_ordinal.set(ordinal);
        }
    }

    fn adjust_cached_ordinal(&mut self, added: usize, removed: usize) {
        if let Some(ord) = self.current_ordinal.get_mut() {
            if added >= removed {
                *ord += added - removed;
            } else {
                *ord -= removed - added;
            }
        }
    }

    fn step_forward(&mut self) -> Option<(usize, usize)> {
        if let Some((page, idx)) = self.current_loc {
            let page_len = self.by_page.get(&page).map_or(0, Vec::len);
            if idx + 1 < page_len {
                if let Some(ord) = self.current_ordinal.get_mut() {
                    *ord += 1;
                }
                return Some((page, idx + 1));
            }
            if let Some((&next_page, _)) = self.by_page.range((Bound::Excluded(page), Bound::Unbounded)).next() {
                if let Some(ord) = self.current_ordinal.get_mut() {
                    *ord += 1;
                }
                return Some((next_page, 0));
            }
        }
        let (&first_page, _) = self.by_page.first_key_value()?;
        self.set_cached_ordinal(0);
        Some((first_page, 0))
    }

    fn step_backward(&mut self) -> Option<(usize, usize)> {
        if let Some((page, idx)) = self.current_loc {
            if idx > 0 {
                if let Some(ord) = self.current_ordinal.get_mut() {
                    *ord -= 1;
                }
                return Some((page, idx - 1));
            }
            if let Some((&prev_page, prev_matches)) = self.by_page.range(..page).next_back() {
                if let Some(ord) = self.current_ordinal.get_mut() {
                    *ord -= 1;
                }
                return Some((prev_page, prev_matches.len().saturating_sub(1)));
            }
        }
        let (&last_page, last_matches) = self.by_page.last_key_value()?;
        let last_idx = last_matches.len().saturating_sub(1);
        self.set_cached_ordinal(self.total.saturating_sub(1));
        Some((last_page, last_idx))
    }
}
