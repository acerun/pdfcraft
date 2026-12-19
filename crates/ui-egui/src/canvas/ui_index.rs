//! Per-page and per-key UI indices over a document's annotations, links, open pop-ups and form
//! widgets, rebuilt lazily when `(content_generation, pages.len(), form.len())` changes.

use std::collections::HashMap;

use pdfcraft_engine::Document;
use pdfcraft_render::{Annotation, Link};

/// Cached per-page and per-key lookup tables derived from [`Document`] for canvas and panel passes.
pub(crate) struct DocUiIndex {
    generation: u64,
    page_count: usize,
    form_count: usize,
    pub(crate) annotations_by_page: Vec<Vec<usize>>,
    pub(crate) open_popups_by_page: Vec<Vec<usize>>,
    pub(crate) links_by_page: Vec<Vec<usize>>,
    pub(crate) widgets_by_page: Vec<Vec<(usize, usize)>>,
    pub(crate) tab_order_by_page: Vec<Vec<(usize, usize)>>,
    pub(crate) annot_by_key: HashMap<(usize, usize), usize>,
    pub(crate) group_primaries: Vec<Option<usize>>,
    pub(crate) group_members: HashMap<usize, Vec<usize>>,
    pub(crate) thread_tops: HashMap<(usize, usize), (usize, usize)>,
    pub(crate) replies_by_top: HashMap<(usize, usize), Vec<usize>>,
    pub(crate) has_comments: bool,
    pub(crate) comment_count: usize,
    pub(crate) reply_count: usize,
    pub(crate) has_fill_sign: bool,
    pub(crate) has_redactions: bool,
    pub(crate) has_open_popups: bool,
    pub(crate) has_fillable_form: bool,
}

impl Default for DocUiIndex {
    fn default() -> Self {
        Self {
            generation: u64::MAX,
            page_count: 0,
            form_count: 0,
            annotations_by_page: Vec::new(),
            open_popups_by_page: Vec::new(),
            links_by_page: Vec::new(),
            widgets_by_page: Vec::new(),
            tab_order_by_page: Vec::new(),
            annot_by_key: HashMap::new(),
            group_primaries: Vec::new(),
            group_members: HashMap::new(),
            thread_tops: HashMap::new(),
            replies_by_top: HashMap::new(),
            has_comments: false,
            comment_count: 0,
            reply_count: 0,
            has_fill_sign: false,
            has_redactions: false,
            has_open_popups: false,
            has_fillable_form: false,
        }
    }
}

impl DocUiIndex {
    /// Sync index with `doc`. O(1) no-op when `(content_generation, pages.len(), form.len())` unchanged.
    pub(crate) fn sync(&mut self, doc: &Document) {
        let generation = doc.content_generation();
        let page_count = doc.info.pages.len();
        let form_count = doc.form.len();
        if self.generation == generation && self.page_count == page_count && self.form_count == form_count {
            return;
        }
        self.generation = generation;
        self.page_count = page_count;
        self.form_count = form_count;
        self.rebuild_annotations(&doc.info.annotations, page_count);
        self.rebuild_links(&doc.info.links, page_count);
        self.rebuild_form(doc, page_count);
    }

    pub(crate) fn invalidate(&mut self) {
        self.generation = u64::MAX;
    }

    pub(crate) fn page_annotations(&self, page: usize) -> &[usize] {
        self.annotations_by_page.get(page).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn page_open_popups(&self, page: usize) -> &[usize] {
        self.open_popups_by_page.get(page).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn page_links(&self, page: usize) -> &[usize] {
        self.links_by_page.get(page).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn page_widgets(&self, page: usize) -> &[(usize, usize)] {
        self.widgets_by_page.get(page).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn page_tab_order(&self, page: usize) -> &[(usize, usize)] {
        self.tab_order_by_page.get(page).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn annot_index(&self, page: usize, index: usize) -> Option<usize> {
        self.annot_by_key.get(&(page, index)).copied()
    }

    pub(crate) fn group_members_of(&self, primary_idx: usize) -> &[usize] {
        self.group_members.get(&primary_idx).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn replies_for_top(&self, page: usize, index: usize) -> &[usize] {
        self.replies_by_top.get(&(page, index)).map_or(&[], Vec::as_slice)
    }

    fn rebuild_annotations(&mut self, annotations: &[Annotation], page_count: usize) {
        reset_buckets(&mut self.annotations_by_page, page_count);
        reset_buckets(&mut self.open_popups_by_page, page_count);
        self.annot_by_key.clear();
        self.group_primaries.clear();
        self.group_members.clear();
        self.thread_tops.clear();
        self.replies_by_top.clear();
        self.comment_count = 0;
        self.reply_count = 0;
        self.has_fill_sign = false;
        self.has_redactions = false;
        self.has_open_popups = false;

        let mut has_group_member = false;
        let mut has_reply = false;
        for (i, a) in annotations.iter().enumerate() {
            self.annot_by_key.entry((a.page, a.index)).or_insert(i);
            if let Some(bucket) = self.annotations_by_page.get_mut(a.page) {
                bucket.push(i);
            }
            if has_open_popup(a)
                && let Some(bucket) = self.open_popups_by_page.get_mut(a.page)
            {
                bucket.push(i);
                self.has_open_popups = true;
            }
            if a.is_comment() {
                self.comment_count += 1;
            }
            if a.is_reply() {
                has_reply = true;
                if a.state.is_none() && !a.is_group_member() {
                    self.reply_count += 1;
                }
            }
            has_group_member |= a.is_group_member();
            self.has_fill_sign |= a.fill_sign;
            self.has_redactions |= a.subtype == "Redact";
        }
        self.has_comments = self.comment_count > 0;
        sort_page_annotations(&mut self.annotations_by_page, annotations);
        self.rebuild_groups(annotations, has_group_member);
        self.rebuild_threads(annotations, has_reply);
    }

    fn rebuild_groups(&mut self, annotations: &[Annotation], has_group_member: bool) {
        if !has_group_member {
            self.group_primaries.resize(annotations.len(), None);
            return;
        }
        self.group_primaries = pdfcraft_render::group_primaries(annotations);
        for (i, primary) in self.group_primaries.iter().enumerate() {
            if let Some(p) = *primary {
                self.group_members.entry(p).or_default().push(i);
            }
        }
    }

    fn rebuild_threads(&mut self, annotations: &[Annotation], has_reply: bool) {
        if !has_reply {
            return;
        }
        self.thread_tops = pdfcraft_render::thread_tops(annotations);
        for (i, a) in annotations.iter().enumerate() {
            if a.is_group_member() || a.state.is_some() {
                continue;
            }
            if let Some(parent) = a.parent {
                let top = self.thread_tops.get(&(a.page, a.index)).copied().unwrap_or(parent);
                self.replies_by_top.entry(top).or_default().push(i);
            }
        }
    }

    fn rebuild_links(&mut self, links: &[Link], page_count: usize) {
        reset_buckets(&mut self.links_by_page, page_count);
        for (i, link) in links.iter().enumerate() {
            if let Some(bucket) = self.links_by_page.get_mut(link.page) {
                bucket.push(i);
            }
        }
    }

    fn rebuild_form(&mut self, doc: &Document, page_count: usize) {
        reset_buckets(&mut self.widgets_by_page, page_count);
        reset_buckets(&mut self.tab_order_by_page, page_count);
        self.has_fillable_form = !doc.form.is_empty();
        if doc.form.is_empty() {
            return;
        }
        for (fi, field) in doc.form.iter().enumerate() {
            for (wi, widget) in field.widgets.iter().enumerate() {
                if let Some(page) = widget.page
                    && let Some(bucket) = self.widgets_by_page.get_mut(page)
                {
                    bucket.push((fi, wi));
                }
            }
        }
        for (fi, wi) in crate::forms_ui::tab_order(&doc.form, &doc.info) {
            if let Some(page) = doc.form.get(fi).and_then(|f| f.widgets.get(wi)).and_then(|w| w.page)
                && let Some(bucket) = self.tab_order_by_page.get_mut(page)
            {
                bucket.push((fi, wi));
            }
        }
    }
}

/// Clears each existing bucket and resizes the outer table to `page_count`, retaining inner capacity.
fn reset_buckets<T>(buckets: &mut Vec<Vec<T>>, page_count: usize) {
    for bucket in buckets.iter_mut() {
        bucket.clear();
    }
    buckets.resize_with(page_count, Vec::new);
}

/// Matches `tools/comments/popups.rs::has_popup` combined with the pop-up's `/Open` flag.
fn has_open_popup(a: &Annotation) -> bool {
    a.subtype != "FreeText" && !a.fill_sign && a.is_comment() && a.popup.is_some_and(|w| w.open)
}

/// Orders each page's annotation indices in `/Annots` paint order (`Annotation::index` ascending).
fn sort_page_annotations(by_page: &mut [Vec<usize>], annotations: &[Annotation]) {
    for page_annots in by_page {
        if page_annots.len() > 1 {
            page_annots.sort_by_key(|&i| annotations.get(i).map_or(usize::MAX, |a| a.index));
        }
    }
}
