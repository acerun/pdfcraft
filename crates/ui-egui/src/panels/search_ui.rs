//! Edit ▸ Advanced Search (⇧⌘F): the search in a side panel that lists every match with its
//! context, page by page; click a result to go to it. It shares the find bar's search.
// PLAN: assumed `super::right::PanelResult` (pdf-chrome-w13).

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use craft::behavior::{DisplayOrder, IconId, ItemSource, Selection, SelectionChange};
use craft::text::find::FindMatch;
use craft::theme::TypeRole;
use craft::ui::buttons::IconButton;
use craft::ui::choice::Checkbox;
use craft::ui::contract::{ActivateOn, Bind, CollectionEvent, Props as _, SelectMode, Show as _, ShowCollection as _, ShowContainer as _, clicked};
use craft::ui::display::{Shade, Text};
use craft::ui::layout_components::Row;
use craft::ui::list::{List, ListRow, RowInk};
use craft::ui::runtime::env::Label;
use craft::ui::runtime::focus::{self, FocusTarget};
use craft::ui::style::Span;
use craft::ui::text::TextField;
use pdfcraft_engine::DocId;
use pdfcraft_render::{PageInfo, PageText};

use super::right::PanelResult;
use crate::PdfCraftApp;
use crate::canvas::DocView;
use crate::canvas::search_coord::SearchIndex;

/// Characters of context shown on each side of a match.
const CONTEXT: usize = 36;
/// The most results listed in the Search sidebar (virtualized list).
const MAX_RESULTS: usize = 5000;

/// A row of the results: a page's heading or a match by its index in the search's matches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Hit {
    Page(usize),
    Match(usize),
}

#[derive(Clone, Debug)]
struct CachedSnippet {
    before_text: String,
    hit: String,
    after_text: String,
    name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SearchCacheKey {
    doc_id: DocId,
    matches_gen: u64,
    matches_len: usize,
    query: String,
    case_sensitive: bool,
    whole_words: bool,
}

/// Cached Search panel row projection and preformatted snippets.
/// Rebuilt only when the document, match set, query, or options change.
pub(crate) struct CachedSearchResults {
    key: SearchCacheKey,
    revision: u64,
    rows: Vec<Hit>,
    at: HashMap<Hit, usize>,
    /// Parallel to `rows`: `Some` for `Hit::Match` rows, `None` for `Hit::Page` headings.
    snippets: Vec<Option<CachedSnippet>>,
}

impl CachedSearchResults {
    fn matches_key(&self, key: &SearchCacheKey) -> bool {
        self.key == *key
    }

    fn build(key: SearchCacheKey, matches: &[FindMatch], search_index: Option<&SearchIndex>, texts: &HashMap<usize, Arc<PageText>>) -> Self {
        let mut rows = Vec::new();
        let mut snippets = Vec::new();
        let mut last_page = None;
        for (i, m) in matches.iter().enumerate().take(MAX_RESULTS) {
            let Some((before, hit, after)) = snippet_parts(search_index, texts, m.page, &m.range) else {
                continue;
            };
            if last_page != Some(m.page) {
                rows.push(Hit::Page(m.page));
                snippets.push(None);
                last_page = Some(m.page);
            }
            let name = format!("…{before} {hit} {after}…");
            let before_text = format!("…{before} ");
            let after_text = format!(" {after}…");
            rows.push(Hit::Match(i));
            snippets.push(Some(CachedSnippet { before_text, hit, after_text, name }));
        }
        let at = rows.iter().cloned().enumerate().map(|(i, h)| (h, i)).collect();
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        rows.len().hash(&mut hasher);
        let revision = hasher.finish();
        Self { key, revision, rows, at, snippets }
    }

    fn snippet_for(&self, key: &Hit) -> Option<&CachedSnippet> {
        let &idx = self.at.get(key)?;
        self.snippets.get(idx)?.as_ref()
    }
}

impl DisplayOrder<Hit> for CachedSearchResults {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn key(&self, at: usize) -> Hit {
        self.rows.get(at).cloned().unwrap_or(Hit::Page(0))
    }

    fn index_of(&self, key: &Hit) -> Option<usize> {
        self.at.get(key).copied()
    }

    fn revision(&self) -> Option<u64> {
        Some(self.revision)
    }

    fn is_section(&self, at: usize) -> bool {
        matches!(self.rows.get(at), Some(Hit::Page(_)))
    }
}

impl ItemSource<Hit> for CachedSearchResults {}

fn snippet_parts(
    search_index: Option<&SearchIndex>,
    texts: &HashMap<usize, Arc<PageText>>,
    page: usize,
    range: &Range<usize>,
) -> Option<(String, String, String)> {
    if let Some(sp) = search_index.and_then(|idx| idx.get(page)) {
        return Some(sp.snippet_parts(range, CONTEXT));
    }
    let text = texts.get(&page)?;
    let n = text.glyphs.len();
    let flat = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let before = flat(text.text_of(range.start.saturating_sub(CONTEXT)..range.start.min(n)));
    let hit = flat(text.text_of(range.start.min(n)..range.end.min(n)));
    let after = flat(text.text_of(range.end.min(n)..range.end.saturating_add(CONTEXT).min(n)));
    Some((before, hit, after))
}

fn status_text(query: &str, count: usize, searched: usize, pages: usize) -> String {
    if query.trim().is_empty() {
        String::new()
    } else if count == 0 && searched < pages {
        crate::i18n::fmt(tl!("Searching… {s} of {p} pages"), &[("s", &searched.to_string()), ("p", &pages.to_string())])
    } else {
        let more = if searched < pages {
            crate::i18n::fmt(tl!(" (searching… {s} of {p} pages)"), &[("s", &searched.to_string()), ("p", &pages.to_string())])
        } else {
            String::new()
        };
        // English keeps its singular; Chinese has no plural.
        let label =
            if count == 1 { crate::i18n::fmt(tl!("1 instance"), &[]) } else { crate::i18n::fmt(tl!("{n} instances"), &[("n", &count.to_string())]) };
        format!("{label}{more}")
    }
}

fn render_row(key: &Hit, cached: &CachedSearchResults, page_info: &[PageInfo]) -> ListRow<'static> {
    match key {
        Hit::Page(p) => {
            // The page's label (iv, A-1), as the page box and the other panels show it.
            let label = page_info.get(*p).map_or_else(|| (p + 1).to_string(), |info| info.label.clone());
            ListRow::new(crate::i18n::fmt(tl!("Page {label}"), &[("label", &label)])).section_heading()
        }
        Hit::Match(i) => {
            let Some(snip) = cached.snippet_for(key) else {
                return ListRow::new(Label::Empty);
            };
            ListRow::new(format!("#{}", i + 1))
                .role(TypeRole::Caption)
                .ink(RowInk::Muted)
                .lines(vec![
                    Span::new(snip.before_text.clone()).muted(),
                    Span::new(snip.hit.clone()).highlight().strong(),
                    Span::new(snip.after_text.clone()).muted(),
                ])
                .line_limit(3)
                .accessible_name(snip.name.clone())
                .tooltip(tl!("Go to this result").to_string())
        }
    }
}

/// Draw the Search panel with its query, options, progress and clickable result excerpts.
pub(crate) fn show(app: &mut PdfCraftApp, ui: &mut egui::Ui) -> PanelResult {
    let result = PanelResult::default();
    let Some((index, id)) = app.active_ids() else { return result };
    let page_info: &[PageInfo] = app.session.get(id).map_or(&[], |d| &d.info.pages);
    let pages = page_info.len();
    let runs_inline = app.host.jobs_shared().runs_inline();
    let Some(view) = app.views.get_mut(index) else { return result };
    let find = view.find.get_or_insert_with(Default::default);
    find.in_panel = true;
    Text::new(tl!("What word or phrase would you like to search for?").to_string()).show(ui);
    let opening = find.bar.is_opening();
    let field = TextField::search(tl!("Search").to_string(), Bind::bound(&mut find.query))
        .placeholder(tl!("Search"))
        .select_on_focus()
        .select_all(opening)
        .submits()
        .show(ui);
    // The bar was asked for (⇧⌘F, also with the panel open): keep asking across measuring runs
    // until the field actually holds focus (matching FindBar).
    if opening {
        focus::request(ui.ctx(), FocusTarget::Id(field.response.id));
        if focus::is_focused(ui.ctx(), field.response.id) {
            let _ = find.bar.taken();
        }
    }
    let mut step = field.submitted.then_some(!field.submit_mods.shift);
    let before = (find.options.whole_word, find.options.match_case);
    Row::new().show(ui, |ui, _| {
        Checkbox::new(Bind::bound(&mut find.options.whole_word)).label(tl!("Whole words only").to_string()).show(ui);
        Checkbox::new(Bind::bound(&mut find.options.match_case)).label(tl!("Case-sensitive").to_string()).show(ui);
    });
    if before != (find.options.whole_word, find.options.match_case) {
        find.case_query.clear();
    }
    if find.query != find.case_query {
        view.rerun_find();
    }
    view.sync_search(&app.session, ui.ctx(), runs_inline);
    let searched = view.search_progress();
    let (status, match_count, current_idx, show_empty) = match view.find.as_ref() {
        Some(find) => {
            let count = find.matches.len();
            let status = status_text(&find.query, count, searched, pages);
            let show_empty = !find.query.trim().is_empty() && searched >= pages && count == 0;
            (status, count, find.matches.current(), show_empty)
        }
        None => return result,
    };
    if !status.is_empty() {
        Row::new().show(ui, |ui, _| {
            Text::new(status.clone()).show(ui);
            if match_count > 0 {
                if let Some(cur) = current_idx {
                    Text::new(format!("({}/{})", cur + 1, match_count)).shade(Shade::Muted).show(ui);
                }
                if clicked(&IconButton::new(IconId::new("chevron_up")).label(tl!("Previous match").to_string()).show(ui)) {
                    step = Some(false);
                }
                if clicked(&IconButton::new(IconId::new("chevron_down")).label(tl!("Next match").to_string()).show(ui)) {
                    step = Some(true);
                }
            }
        });
        if match_count > MAX_RESULTS {
            Text::new(crate::i18n::fmt(tl!("Showing first {n} results"), &[("n", &MAX_RESULTS.to_string())])).shade(Shade::Muted).show(ui);
        }
    }
    if let Some(forward) = step {
        view.find_step(forward);
    }
    let DocView { find, search_coord, search_cache, session, .. } = &mut *view;
    let Some(find) = find.as_mut() else { return result };
    let matches = find.matches.matches();
    let cache_key = SearchCacheKey {
        doc_id: id,
        matches_gen: find.matches_gen,
        matches_len: matches.len(),
        query: find.case_query.clone(),
        case_sensitive: find.options.match_case,
        whole_words: find.options.whole_word,
    };
    if search_cache.as_ref().is_none_or(|c| !c.matches_key(&cache_key)) {
        *search_cache = Some(CachedSearchResults::build(cache_key, matches, search_coord.index(), &session.texts));
    }
    let Some(cached) = search_cache.as_ref() else { return result };
    let current_match = find.matches.current();
    let reveal_key = (find.matches_gen, current_match);
    let reveal_hit = if find.last_revealed_match != Some(reveal_key) {
        find.last_revealed_match = Some(reveal_key);
        current_match.filter(|&i| i < MAX_RESULTS).map(Hit::Match)
    } else {
        None
    };
    let current = current_match.map(|i| Selection::single(Hit::Match(i))).unwrap_or_default();
    let mut list = List::<Hit>::new(tl!("Search results").to_string())
        .id(egui::Id::unique(("search-results", id.0)))
        .select(SelectMode::Single)
        .activate(ActivateOn::Click)
        .selection(Bind::given(current));
    if let Some(hit) = reveal_hit {
        list = list.reveal(hit);
    }
    if show_empty {
        list = list.empty(tl!("No matches."));
    }
    let out = list.show_items(ui, cached, &mut |key, _| render_row(key, cached, page_info));
    let mut go = None;
    for event in &out.events {
        match event {
            CollectionEvent::Selection { change: SelectionChange::Set(keys), .. } => {
                if let Some(Hit::Match(i)) = keys.last() {
                    go = Some(*i);
                }
            }
            CollectionEvent::Activate(Hit::Match(i)) => go = Some(*i),
            _ => {}
        }
    }
    if let Some(i) = go {
        view.go_to_match(i);
    }
    result
}
