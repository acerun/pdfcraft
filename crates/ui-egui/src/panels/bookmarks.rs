use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::right::PanelResult;
use super::{Nav, PdfCraftApp};
use craft::behavior::IconId;
use craft::behavior::{DisplayOrder, EditEvent, ItemSource, Mixed, Selection, SelectionChange};
use craft::i18n::matcher::Matcher;
use craft::keymap::CommandRef;
use craft::theme::ControlSize;
use craft::ui::buttons::IconButton;
use craft::ui::choice::Checkbox;
use craft::ui::contract::{
    ActivateOn, Bind, CollectionEvent, Props, SelectMode, Show, ShowCollection, ShowContainer, rename_pending, request_rename,
};
use craft::ui::list::{HueTarget, List, ListRow, OpenSet};
use craft::ui::menu::{Menu, MenuItem, PanelRow};
use craft::ui::notices::Notice;
use craft::ui::primitives::IconSpec;
use craft::ui::style::DataColor;
use craft::ui::text::TextField;
use pdfcraft_render::{DestView, DocInfo, OutlineItem, PageInfo};

/// What the user asked to do with a bookmark (applied after the panel is drawn).
#[derive(Clone, Debug, PartialEq)]
pub enum BmAction {
    /// New "Untitled" bookmark for the current page, after the selected one (⌘B).
    New,
    StartRename(Vec<usize>),
    Rename(Vec<usize>, String),
    SetToCurrentPage(Vec<usize>),
    /// Make the title bold or italic or not (`None` keeps that one).
    SetStyle(Vec<usize>, Option<bool>, Option<bool>),
    /// Colour the title; black is the default.
    SetColor(Vec<usize>, [f64; 3]),
    Delete(Vec<usize>),
    MoveUp(Vec<usize>),
    MoveDown(Vec<usize>),
    /// Make it the last child of the bookmark above it.
    Indent(Vec<usize>),
    /// Move it out to follow its parent.
    Outdent(Vec<usize>),
    /// Copy the bookmark and everything under it to the bookmark clipboard.
    Copy(Vec<usize>),
    /// Copy it, then delete it (one undo step: only the delete changes the document).
    Cut(Vec<usize>),
    /// Paste the bookmark clipboard under `parent` at `index` (past the end appends).
    Paste {
        parent: Vec<usize>,
        index: usize,
    },
    /// Bookmarks from the tagged headings, under a new first "Untitled" bookmark.
    FromStructure,
    /// Open New bookmarks from text styles, to choose a style per bookmark level (#1693).
    FromTextStyles,
}

/// Outline nesting the panel lists; the engine bounds what it reads, this bounds what the panel walks.
const MAX_DEPTH: usize = 256;

/// The id of a document's bookmark list, so a new bookmark's rename can be requested from outside the panel.
pub(crate) fn list_id(doc: pdfcraft_engine::DocId) -> egui::Id {
    egui::Id::unique(("bookmark-list", doc.0))
}

/// Temp-data id for the bookmark path kept visible while an inline rename runs during search.
fn rename_keep_id(list: egui::Id) -> egui::Id {
    list.with("rename-keep")
}

/// Lifecycle of a bookmark path kept visible while its inline rename runs during search.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameKeep {
    Pending(Arc<[usize]>),
    Active(Arc<[usize]>),
}

impl RenameKeep {
    fn path(&self) -> &[usize] {
        match self {
            Self::Pending(path) | Self::Active(path) => path.as_ref(),
        }
    }

    fn path_arc(&self) -> Arc<[usize]> {
        match self {
            Self::Pending(path) | Self::Active(path) => Arc::clone(path),
        }
    }
}

/// Asks the bookmark list of `doc` to open the rename editor on the bookmark at `path`.
pub(crate) fn start_rename(ctx: &egui::Context, doc: pdfcraft_engine::DocId, path: &[usize]) {
    let key: Arc<[usize]> = Arc::from(path);
    let id = list_id(doc);
    request_rename(ctx, id, &key);
    ctx.data_mut(|d| d.insert_temp(rename_keep_id(id), Some(RenameKeep::Pending(key))));
}

/// The Bookmark options menu rows.
pub(super) fn options_menu(_app: &PdfCraftApp) -> Vec<PanelRow> {
    [
        "bookmark.from_structure",
        "bookmark.from_text_styles",
        "bookmark.paste",
        "bookmark.follow_page",
        "bookmark.expand_all",
        "bookmark.collapse_all",
        "bookmark.expand_level",
    ]
    .into_iter()
    .map(|id| PanelRow::Command(CommandRef::new(id)))
    .collect()
}

/// The header's Follow current page, Expand all, Collapse all, and New bookmark buttons.
pub(super) fn header(app: &PdfCraftApp, ui: &mut egui::Ui) {
    let doc = app.active_ids().and_then(|(_, id)| app.session.get(id));
    let has_outline = doc.is_some_and(|d| !d.info.outline.is_empty());
    let has_nested = doc.is_some_and(|d| d.info.outline.iter().any(|item| !item.children.is_empty()));
    let editable = doc.is_some_and(|d| d.allows_assembly() && d.read_only_reason.is_none());
    let prev_gap = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = craft::ui::runtime::env::Env::of(ui).tokens.space.gap.tight;
    if has_outline {
        IconButton::command(IconSpec::svg(IconId::new("sampler")), CommandRef::new("bookmark.follow_page"))
            .size(ControlSize::Sm)
            .selected(app.bookmarks_follow)
            .show(ui);
    }
    if has_nested {
        IconButton::command(IconSpec::svg(IconId::new("chevrons-down")), CommandRef::new("bookmark.expand_all")).size(ControlSize::Sm).show(ui);
        IconButton::command(IconSpec::svg(IconId::new("chevrons-up")), CommandRef::new("bookmark.collapse_all")).size(ControlSize::Sm).show(ui);
    }
    if editable {
        IconButton::command(IconSpec::svg(IconId::new("bookmark-plus")), CommandRef::new("bookmark.add")).size(ControlSize::Sm).show(ui);
    }
    ui.spacing_mut().item_spacing.x = prev_gap;
}

/// Opens the groups of `outline` shallower than `level` and closes the others: `usize::MAX` opens every group, `0`
/// closes every group.
pub(crate) fn expand_to(view: &mut crate::DocView, outline: &[OutlineItem], level: usize) {
    fn walk(items: &[OutlineItem], depth: usize, level: usize, path: &mut Vec<usize>, open: &mut OpenSet<Vec<usize>>) {
        if depth >= MAX_DEPTH {
            return;
        }
        for (i, item) in items.iter().enumerate() {
            path.push(i);
            if !item.children.is_empty() {
                open.set(path, depth < level);
                walk(&item.children, depth + 1, level, path, open);
            }
            path.pop();
        }
    }
    // PLAN: assumed `DocView::bookmarks_open: OpenSet<Vec<usize>>` (pdf-canvas-w8); the outline's open state lives
    // on the view, not in the document.
    walk(outline, 0, level, &mut Vec::new(), &mut view.bookmarks_open);
    view.bookmarks_open_gen = view.bookmarks_open_gen.wrapping_add(1);
}

/// The groups of `outline` open as the file says: only a positive `/Count` opens one, at every level (ISO 32000-2
/// §12.3.3, Table 151). A view starts with them so; the reader's opening and closing changes them from there.
pub(crate) fn opened_as_filed(outline: &[OutlineItem]) -> OpenSet<Vec<usize>> {
    fn walk(items: &[OutlineItem], depth: usize, path: &mut Vec<usize>, open: &mut OpenSet<Vec<usize>>) {
        if depth >= MAX_DEPTH {
            return;
        }
        for (i, item) in items.iter().enumerate() {
            path.push(i);
            if !item.children.is_empty() {
                open.set(path, item.open);
                walk(&item.children, depth + 1, path, open);
            }
            path.pop();
        }
    }
    let mut open = OpenSet::default();
    walk(outline, 0, &mut Vec::new(), &mut open);
    open
}

/// How a bookmark's title is drawn: bold at depth 0 and where the file says, italic where it says, in its own colour
/// (ISO 32000-2 §12.3.3, Tables 151 and 152). The row keeps the colour readable.
fn title_style(item: &OutlineItem, depth: usize) -> (bool, bool, Option<DataColor>) {
    let color = item.color.map(|rgb| {
        // Each component is within 0–1, so the rounded value fits a byte.
        let [r, g, b] = rgb.map(|c| (c * 255.0).round() as u8);
        DataColor::new(egui::Color32::from_rgb(r, g, b))
    });
    (item.bold || depth == 0, item.italic, color)
}

fn item_at<'a>(outline: &'a [OutlineItem], path: &[usize]) -> Option<&'a OutlineItem> {
    let (&first, rest) = path.split_first()?;
    let mut item = outline.get(first)?;
    for &i in rest {
        item = item.children.get(i)?;
    }
    Some(item)
}

fn groups(items: &[OutlineItem], path: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
    if path.len() >= MAX_DEPTH {
        return;
    }
    for (i, item) in items.iter().enumerate() {
        path.push(i);
        if !item.children.is_empty() {
            out.push(path.clone());
            groups(&item.children, path, out);
        }
        path.pop();
    }
}

/// Last document position synchronized by "Follow current page".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FollowedBookmark {
    doc_id: pdfcraft_engine::DocId,
    generation: u64,
    reload_generation: u64,
    page: usize,
    top_bucket: i32,
}

#[derive(Clone, Debug)]
struct OutlineAnchor {
    page: usize,
    top_frac: f32,
    path: Arc<[usize]>,
}

/// Flat DFS outline anchor table cached per outline generation so bookmark following stays O(1)
/// on steady-state frames and never walks the nested outline tree during scrolling.
#[derive(Debug)]
pub(crate) struct OutlineFollowIndex {
    doc_id: pdfcraft_engine::DocId,
    generation: u64,
    reload_generation: u64,
    anchors: Vec<OutlineAnchor>,
    multi_on_page: HashMap<usize, u16>,
}

impl OutlineFollowIndex {
    fn matches(&self, doc_id: pdfcraft_engine::DocId, generation: u64, reload_generation: u64) -> bool {
        self.doc_id == doc_id && self.generation == generation && self.reload_generation == reload_generation
    }

    fn build(doc_id: pdfcraft_engine::DocId, generation: u64, reload_generation: u64, info: &DocInfo) -> Self {
        fn walk(items: &[OutlineItem], pages: &[PageInfo], path: &mut Vec<usize>, out: &mut Vec<OutlineAnchor>, counts: &mut HashMap<usize, u16>) {
            if path.len() >= MAX_DEPTH {
                return;
            }
            for (i, item) in items.iter().enumerate() {
                path.push(i);
                if let Some(page) = item.page {
                    let top_frac = pages.get(page).map_or(0.0, |p| dest_top_fraction(p, item.view));
                    out.push(OutlineAnchor { page, top_frac, path: Arc::from(path.as_slice()) });
                    let count = counts.entry(page).or_insert(0);
                    *count = count.saturating_add(1);
                }
                if !item.children.is_empty() {
                    walk(&item.children, pages, path, out, counts);
                }
                path.pop();
            }
        }
        let mut anchors = Vec::new();
        let mut multi_on_page = HashMap::new();
        walk(&info.outline, &info.pages, &mut Vec::new(), &mut anchors, &mut multi_on_page);
        multi_on_page.retain(|_, c| *c > 1);
        Self { doc_id, generation, reload_generation, anchors, multi_on_page }
    }

    fn has_multiple_on_page(&self, page: usize) -> bool {
        self.multi_on_page.contains_key(&page)
    }

    /// Returns the deepest/latest bookmark in outline order covering `(page, top_frac)`.
    /// A bookmark near the top of `page` (within 12% of the viewport top) activates as soon as
    /// `page` is reached so chapter headings below the top margin highlight immediately.
    fn match_position(&self, page: usize, top_frac: f32) -> Option<Arc<[usize]>> {
        const SAME_PAGE_SLACK: f32 = 0.12;
        let mut best: Option<&OutlineAnchor> = None;
        let mut first_on_page: Option<&OutlineAnchor> = None;
        for anchor in &self.anchors {
            if anchor.page < page {
                best = Some(anchor);
            } else if anchor.page == page {
                if first_on_page.is_none() {
                    first_on_page = Some(anchor);
                }
                if anchor.top_frac <= top_frac + SAME_PAGE_SLACK {
                    best = Some(anchor);
                }
            }
        }
        best.or(first_on_page).map(|a| Arc::clone(&a.path))
    }
}

fn dest_top_fraction(page: &PageInfo, dest: DestView) -> f32 {
    let top = match dest {
        DestView::Xyz { top: Some(y), .. } | DestView::FitH { top: Some(y) } => Some(y),
        DestView::FitR { rect } => Some(rect[1].max(rect[3])),
        _ => None,
    };
    top.and_then(|y| page.dest_fraction(None, Some(y), 0)[1]).map_or(0.0, |f| f.clamp(0.0, 1.0))
}

fn ensure_follow_index<'a>(
    cache: &'a mut Option<OutlineFollowIndex>,
    doc_id: pdfcraft_engine::DocId,
    generation: u64,
    reload_generation: u64,
    info: &DocInfo,
) -> &'a OutlineFollowIndex {
    if cache.as_ref().is_some_and(|c| !c.matches(doc_id, generation, reload_generation)) {
        *cache = None;
    }
    cache.get_or_insert_with(|| OutlineFollowIndex::build(doc_id, generation, reload_generation, info))
}

/// Ensures every ancestor group of `path` is expanded in `open`; returns whether any fold opened.
pub(crate) fn expand_ancestors(open: &mut OpenSet<Vec<usize>>, path: &[usize]) -> bool {
    let mut changed = false;
    for len in 1..path.len() {
        let ancestor = path[..len].to_vec();
        if !open.is_open(&ancestor) {
            open.set(&ancestor, true);
            changed = true;
        }
    }
    changed
}

/// One flattened bookmark row ready for `List` display without walking `DocInfo::outline`.
#[derive(Clone, Debug)]
pub(crate) struct FlatBookmarkRow {
    pub(crate) path: Arc<[usize]>,
    pub(crate) title: Arc<str>,
    pub(crate) page_label: Option<Arc<str>>,
    pub(crate) depth: usize,
    pub(crate) has_children: bool,
    pub(crate) open: bool,
    pub(crate) page: Option<usize>,
    pub(crate) strong: bool,
    pub(crate) italic: bool,
    pub(crate) color: Option<DataColor>,
}

/// Cached flattened bookmark rows for the Bookmarks panel.
#[derive(Debug)]
pub(crate) struct CachedBookmarks {
    doc_id: pdfcraft_engine::DocId,
    generation: u64,
    reload_generation: u64,
    open_gen: u64,
    query: String,
    locale: String,
    kept_rename: Option<Arc<[usize]>>,
    revision: u64,
    rows: Vec<FlatBookmarkRow>,
    index_by_path: HashMap<Arc<[usize]>, usize>,
}

struct BookmarksCacheKey<'a> {
    doc_id: pdfcraft_engine::DocId,
    generation: u64,
    reload_generation: u64,
    open_gen: u64,
    query: &'a str,
    locale: &'a str,
    kept_rename: Option<&'a [usize]>,
}

fn make_row(path: &[usize], item: &OutlineItem, pages: &[PageInfo], open: bool) -> FlatBookmarkRow {
    let depth = path.len().saturating_sub(1);
    let (strong, italic, color) = title_style(item, depth);
    let page_label = item.page.and_then(|p| pages.get(p)).map(|p| Arc::<str>::from(p.label.as_str()));
    FlatBookmarkRow {
        path: Arc::from(path),
        title: Arc::from(item.title.as_str()),
        page_label,
        depth,
        has_children: !item.children.is_empty(),
        open,
        page: item.page,
        strong,
        italic,
        color,
    }
}

fn collect_open(items: &[OutlineItem], pages: &[PageInfo], path: &mut Vec<usize>, open_set: &OpenSet<Vec<usize>>, out: &mut Vec<FlatBookmarkRow>) {
    if path.len() >= MAX_DEPTH {
        return;
    }
    for (i, item) in items.iter().enumerate() {
        path.push(i);
        let shown = !item.children.is_empty() && open_set.is_open(path);
        out.push(make_row(path, item, pages, shown));
        if shown {
            collect_open(&item.children, pages, path, open_set, out);
        }
        path.pop();
    }
}

fn collect_filtered(
    items: &[OutlineItem],
    pages: &[PageInfo],
    path: &mut Vec<usize>,
    matcher: &Matcher,
    kept_rename: Option<&[usize]>,
    out: &mut Vec<FlatBookmarkRow>,
) -> bool {
    if path.len() >= MAX_DEPTH {
        return false;
    }
    let mut any = false;
    for (i, item) in items.iter().enumerate() {
        path.push(i);
        let self_hit = matcher.score(&item.title).is_some() || kept_rename.is_some_and(|kept| kept == path.as_slice());
        if item.children.is_empty() {
            if self_hit {
                out.push(make_row(path, item, pages, false));
                any = true;
            }
        } else {
            let slot = out.len();
            out.push(make_row(path, item, pages, true));
            let child_hit = collect_filtered(&item.children, pages, path, matcher, kept_rename, out);
            if self_hit || child_hit {
                any = true;
            } else {
                out.truncate(slot);
            }
        }
        path.pop();
    }
    any
}

impl CachedBookmarks {
    fn matches(&self, key: &BookmarksCacheKey<'_>) -> bool {
        self.doc_id == key.doc_id
            && self.generation == key.generation
            && self.reload_generation == key.reload_generation
            && self.open_gen == key.open_gen
            && self.query == key.query
            && self.locale == key.locale
            && self.kept_rename.as_deref() == key.kept_rename
    }

    fn build(info: &DocInfo, open_set: &OpenSet<Vec<usize>>, key: &BookmarksCacheKey<'_>) -> Self {
        let mut rows = Vec::new();
        let mut path = Vec::new();
        if key.query.is_empty() {
            collect_open(&info.outline, &info.pages, &mut path, open_set, &mut rows);
        } else {
            let matcher = Matcher::new(&craft::i18n::Folder::new(key.locale), key.query);
            collect_filtered(&info.outline, &info.pages, &mut path, &matcher, key.kept_rename, &mut rows);
        }
        let mut index_by_path = HashMap::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            index_by_path.insert(Arc::clone(&row.path), i);
        }
        let mut hasher = DefaultHasher::new();
        key.doc_id.0.hash(&mut hasher);
        key.generation.hash(&mut hasher);
        key.reload_generation.hash(&mut hasher);
        key.open_gen.hash(&mut hasher);
        key.query.hash(&mut hasher);
        key.locale.hash(&mut hasher);
        key.kept_rename.hash(&mut hasher);
        let revision = hasher.finish();
        Self {
            doc_id: key.doc_id,
            generation: key.generation,
            reload_generation: key.reload_generation,
            open_gen: key.open_gen,
            query: key.query.to_owned(),
            locale: key.locale.to_owned(),
            kept_rename: key.kept_rename.map(Arc::from),
            revision,
            rows,
            index_by_path,
        }
    }

    fn row(&self, path: &[usize]) -> Option<&FlatBookmarkRow> {
        let &idx = self.index_by_path.get(path)?;
        self.rows.get(idx)
    }
}

fn ensure_bookmarks_cache<'a>(
    cache: &'a mut Option<CachedBookmarks>,
    info: &DocInfo,
    open_set: &OpenSet<Vec<usize>>,
    key: &BookmarksCacheKey<'_>,
) -> &'a CachedBookmarks {
    if cache.as_ref().is_some_and(|cached| !cached.matches(key)) {
        *cache = None;
    }
    cache.get_or_insert_with(|| CachedBookmarks::build(info, open_set, key))
}

impl DisplayOrder<Arc<[usize]>> for CachedBookmarks {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn key(&self, at: usize) -> Arc<[usize]> {
        self.rows.get(at).map(|r| Arc::clone(&r.path)).unwrap_or_else(|| Arc::<[usize]>::from([]))
    }

    fn index_of(&self, key: &Arc<[usize]>) -> Option<usize> {
        self.index_by_path.get(key.as_ref()).copied()
    }

    fn depth(&self, at: usize) -> usize {
        self.rows.get(at).map_or(0, |r| r.depth)
    }

    fn has_children(&self, at: usize) -> bool {
        self.rows.get(at).is_some_and(|r| r.has_children)
    }

    fn open(&self, at: usize) -> bool {
        self.rows.get(at).is_some_and(|r| r.open)
    }

    /// The title: what the rename field starts from and type-ahead matches.
    fn text(&self, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        self.rows.get(at).map(|r| std::borrow::Cow::Borrowed(r.title.as_ref()))
    }

    fn revision(&self) -> Option<u64> {
        Some(self.revision)
    }
}

impl ItemSource<Arc<[usize]>> for CachedBookmarks {}

fn query_stamp(query: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    query.hash(&mut hasher);
    hasher.finish()
}

struct MenuCx<'a> {
    outline: &'a [OutlineItem],
    recent_colours: &'a crate::comments::RecentColours,
    list_id: egui::Id,
    current: usize,
    can_paste: bool,
}

/// Shows the bookmark context menu for `path`, returning `(closed, rename_started)`.
fn show_context_menu(ui: &mut egui::Ui, anchor: &egui::Response, cx: &MenuCx<'_>, path: &Arc<[usize]>, result: &mut PanelResult) -> (bool, bool) {
    let mut rename_started = false;
    let menu = Menu::context(tl!("Bookmark"), anchor).show(ui, |ui, _| {
        let depth = path.len().saturating_sub(1);
        let i = path.last().copied().unwrap_or(0);
        let siblings = match path.split_last() {
            Some((_, parent)) if !parent.is_empty() => item_at(cx.outline, parent).map_or(0, |p| p.children.len()),
            _ => cx.outline.len(),
        };
        // Held apart from `result` so the style and colour submenus can set the choice too.
        let picked = std::cell::Cell::new(None);
        let pick = |ui: &mut egui::Ui, label: &'static str, enabled: bool, action: BmAction| {
            if MenuItem::new(label).enabled(enabled).show(ui).ran {
                picked.set(Some(action));
            }
        };
        if MenuItem::new(tl!("Rename")).show(ui).ran {
            request_rename(ui.ctx(), cx.list_id, path);
            rename_started = true;
        }
        let set_page = crate::i18n::fmt(tl!("Set to current page ({n})"), &[("n", &(cx.current + 1).to_string())]);
        if MenuItem::new(set_page).show(ui).ran {
            picked.set(Some(BmAction::SetToCurrentPage(path.to_vec())));
        }
        if let Some(item) = item_at(cx.outline, path) {
            // The title's style and colour (ISO 32000-2 §12.3.3, Tables 151 and 152).
            let style = MenuItem::new(tl!("Style")).show(ui);
            let mut styled = None;
            Menu::submenu(tl!("Style"), &style.response).show(ui, |ui, _| {
                let (mut bold, mut italic) = (item.bold, item.italic);
                if Checkbox::new(Bind::bound(&mut bold)).label(tl!("Bold")).show(ui).value().is_some() {
                    styled = Some(BmAction::SetStyle(path.to_vec(), Some(bold), None));
                }
                if Checkbox::new(Bind::bound(&mut italic)).label(tl!("Italic")).show(ui).value().is_some() {
                    styled = Some(BmAction::SetStyle(path.to_vec(), None, Some(italic)));
                }
            });
            let colour = MenuItem::new(tl!("Colour")).show(ui);
            Menu::submenu(tl!("Colour"), &colour.response).show(ui, |ui, _| {
                let current = item.color.map(|c| c.map(f64::from));
                if let Some(c) = crate::comments::colours::palette(ui, tl!("Colour"), current, "bookmark.colour", cx.recent_colours).picked {
                    styled = Some(BmAction::SetColor(path.to_vec(), c));
                }
            });
            if styled.is_some() {
                picked.set(styled);
            }
        }
        pick(ui, tl!("Move up"), i > 0, BmAction::MoveUp(path.to_vec()));
        pick(ui, tl!("Move down"), i + 1 < siblings, BmAction::MoveDown(path.to_vec()));
        pick(ui, tl!("Indent"), i > 0, BmAction::Indent(path.to_vec()));
        pick(ui, tl!("Outdent"), depth > 0, BmAction::Outdent(path.to_vec()));
        pick(ui, tl!("Cut"), true, BmAction::Cut(path.to_vec()));
        pick(ui, tl!("Copy"), true, BmAction::Copy(path.to_vec()));
        let parent = path.get(..depth).unwrap_or_default().to_vec();
        pick(ui, tl!("Paste"), cx.can_paste, BmAction::Paste { parent, index: i.saturating_add(1) });
        pick(ui, tl!("Delete"), true, BmAction::Delete(path.to_vec()));
        if let Some(action) = picked.take() {
            result.bookmark = Some(action);
        }
    });
    (menu.output.closed.is_some(), rename_started)
}

/// The Bookmarks panel body: the search field, then the outline as a tree. Navigation goes in `nav`, the actions in
/// `bookmark`.
pub(super) fn body(app: &mut PdfCraftApp, ui: &mut egui::Ui) -> PanelResult {
    let mut result = PanelResult::default();
    let Some((index, id)) = app.active_ids() else { return result };
    let Some(doc) = app.session.get(id) else { return result };
    let editable = doc.allows_assembly() && doc.read_only_reason.is_none();
    let can_paste = app.bookmark_clipboard.is_some();
    let info = &doc.info;
    let outline = info.outline.as_slice();
    let generation = doc.content_generation();
    let reload_generation = doc.reload_generation();
    let Some(view) = app.views.get_mut(index) else { return result };
    let current = view.current();

    if outline.is_empty() {
        // Centred in the panel with a glyph above, as the old panel showed an empty list.
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            craft::ui::display::Icon::new(IconSpec::svg(IconId::new("bookmark-plus"))).show(ui);
            ui.add_space(8.0);
            craft::ui::display::Text::new(tl!("This document has no bookmarks.").to_string()).show(ui);
        });
        return result;
    }

    // The query is the search field's kept value, inside the document's id scope so each document keeps its own.
    let query = ui
        .push_id(view.id.0, |ui| {
            // A kept binding raises no event: the shown value after the pass is the query.
            match TextField::search(tl!("Search"), Bind::<String>::kept()).show(ui).shown {
                Some(Mixed::Same(text)) => text.as_str().to_owned(),
                _ => String::new(),
            }
        })
        .inner;
    let trimmed = query.trim();
    let searching = !trimmed.is_empty();

    let list_id = list_id(id);
    let keep_id = rename_keep_id(list_id);
    let mut rename_keep: Option<RenameKeep> = ui.data(|d| d.get_temp::<Option<RenameKeep>>(keep_id)).flatten();
    let kept_before = rename_keep.as_ref().map(RenameKeep::path_arc);
    let kept_for_search = if searching { rename_keep.as_ref().map(RenameKeep::path) } else { None };

    let mut reveal_path: Option<Arc<[usize]>> = None;
    if app.bookmarks_follow && !searching {
        let top_frac = if view.view.go_to.is_some() {
            0.0
        } else {
            view.page_screen_rect(current)
                .map_or(0.0, |r| if r.height() > 1.0 { ((view.viewport_rect().top() - r.top()) / r.height()).clamp(0.0, 1.0) } else { 0.0 })
        };
        let follow_index = ensure_follow_index(&mut view.bookmarks_follow_index, id, generation, reload_generation, info);
        let top_bucket = if follow_index.has_multiple_on_page(current) { (top_frac * 20.0).round() as i32 } else { 0 };
        let pos = FollowedBookmark { doc_id: id, generation, reload_generation, page: current, top_bucket };
        if view.bookmarks_followed != Some(pos) {
            let matched = follow_index.match_position(current, top_frac);
            view.bookmarks_followed = Some(pos);
            if let Some(path) = matched {
                if expand_ancestors(&mut view.bookmarks_open, &path) {
                    view.bookmarks_open_gen = view.bookmarks_open_gen.wrapping_add(1);
                }
                view.bookmarks_selected = Some(Arc::clone(&path));
                reveal_path = Some(path);
            }
        }
    }

    let cache_key = BookmarksCacheKey {
        doc_id: id,
        generation,
        reload_generation,
        open_gen: view.bookmarks_open_gen,
        query: trimmed,
        locale: crate::i18n::current().code(),
        kept_rename: kept_for_search,
    };
    let rows = ensure_bookmarks_cache(&mut view.bookmarks_cache, info, &view.bookmarks_open, &cache_key);

    let mut held = view
        .bookmarks_selected
        .as_ref()
        .filter(|path| rows.index_of(path).is_some())
        .map(|path| Selection::single(Arc::clone(path)))
        .unwrap_or_default();
    let mut list = List::<Arc<[usize]>>::new(tl!("Bookmarks"))
        .id(list_id)
        .tree(true)
        .select(SelectMode::Single)
        .activate(ActivateOn::Click)
        .rename(editable)
        .selection(Bind::bound(&mut held))
        .rows_stamp(query_stamp(trimmed))
        .empty(tl!("No matches."));
    if let Some(path) = reveal_path {
        list = list.reveal(path);
    }

    let out = list.show_items(ui, rows, &mut |path, icx| {
        let Some(row) = rows.row(path) else { return ListRow::new("") };
        let mut r = ListRow::new(Arc::clone(&row.title)).state(icx.row.clone()).depth(row.depth).strong(row.strong).italic(row.italic);
        if row.has_children {
            r = r.group(row.open);
        }
        if let Some(color) = row.color {
            r = r.hue(color, HueTarget::Label);
        }
        if let Some(page_label) = &row.page_label {
            r = r.trailing(Arc::clone(page_label));
        }
        r
    });

    let menu_id = list_id.with("target");
    let mut target: Option<Arc<[usize]>> = ui.data(|d| d.get_temp::<Option<Arc<[usize]>>>(menu_id)).flatten();
    let activation_clicks = out.activation_clicks;
    for event in out.events {
        match event {
            CollectionEvent::Selection { change: SelectionChange::Set(keys), .. } => {
                view.bookmarks_selected = keys.last().cloned();
            }
            CollectionEvent::Selection { change: SelectionChange::Clear, .. } => {
                view.bookmarks_selected = None;
            }
            CollectionEvent::Activate(path) => {
                view.bookmarks_selected = Some(Arc::clone(&path));
                let double_click = activation_clicks > 0 && activation_clicks.is_multiple_of(2);
                if double_click && !searching && rows.row(&path).is_some_and(|r| r.has_children) {
                    let key = path.to_vec();
                    let open = !view.bookmarks_open.is_open(&key);
                    view.bookmarks_open.set(&key, open);
                    view.bookmarks_open_gen = view.bookmarks_open_gen.wrapping_add(1);
                    ui.ctx().request_repaint();
                } else if let Some(item) = item_at(outline, &path) {
                    let page = rows.row(&path).and_then(|r| r.page).or(item.page);
                    result.nav = match (page, &item.action) {
                        (Some(p), _) => Some(Nav::Dest(p, item.view)),
                        // A web address, another PDF or a layer change, as a link runs it.
                        (None, Some(action)) => Some(Nav::Action(action.clone())),
                        (None, None) => None,
                    };
                }
            }
            CollectionEvent::Open(change) if !searching => {
                let key = change.key.to_vec();
                if change.all {
                    let mut all = Vec::new();
                    groups(outline, &mut Vec::new(), &mut all);
                    view.bookmarks_open.apply(&key, change.open, true, all.iter());
                } else {
                    view.bookmarks_open.set(&key, change.open);
                }
                view.bookmarks_open_gen = view.bookmarks_open_gen.wrapping_add(1);
            }
            CollectionEvent::Rename(edit) => match edit {
                EditEvent::Begin { before: Mixed::Same(rename), .. } => {
                    rename_keep = Some(RenameKeep::Active(Arc::clone(&rename.key)));
                }
                EditEvent::Update { value: rename, .. } => {
                    rename_keep = Some(RenameKeep::Active(Arc::clone(&rename.key)));
                }
                EditEvent::Commit { after: rename, .. } | EditEvent::Set { after: rename, .. } => {
                    rename_keep = None;
                    let title = rename.name.trim();
                    if !title.is_empty() && item_at(outline, &rename.key).is_some_and(|i| i.title != title) {
                        result.bookmark = Some(BmAction::Rename(rename.key.to_vec(), title.to_owned()));
                    }
                }
                EditEvent::Cancel { .. } => {
                    rename_keep = None;
                }
                _ => {}
            },
            CollectionEvent::ContextMenu(request) if editable => target = Some(request.key),
            _ => {}
        }
    }

    if matches!(rename_keep, Some(RenameKeep::Pending(_))) && !rename_pending::<Arc<[usize]>>(ui.ctx(), list_id) {
        rename_keep = None;
    }

    if let Some(path) = target.clone() {
        let menu_cx = MenuCx { outline, recent_colours: &app.recent_colours, list_id, current, can_paste };
        let (closed, rename_started) = show_context_menu(ui, &out.response, &menu_cx, &path, &mut result);
        if rename_started {
            rename_keep = Some(RenameKeep::Pending(path));
        }
        if closed {
            target = None;
        }
    }
    if searching && rename_keep.as_ref().map(RenameKeep::path) != kept_before.as_deref() {
        ui.ctx().request_repaint();
    }
    // PLAN: the open menu's target is egui temp data; the panel's component memory would hold it (as `history.rs`
    // does) once pdf-chrome-w13 passes the body its `BodyCx`.
    ui.data_mut(|d| {
        d.insert_temp(menu_id, target);
        d.insert_temp(keep_id, rename_keep);
    });

    if info.outline_more {
        Notice::new(
            craft::theme::variant::Tone::Neutral,
            tl!("Some bookmarks are not shown here: the panel lists a limited number, nested a limited depth."),
        )
        .show(ui);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_render::DestView;

    fn item(title: &str, page: Option<usize>, open: bool, children: Vec<OutlineItem>) -> OutlineItem {
        OutlineItem { title: title.into(), page, view: DestView::Top, action: None, children, open, color: None, italic: false, bold: false }
    }

    #[test]
    fn cached_bookmarks_reuses_rows_and_filters_with_ancestors_and_kept_rename() {
        let reports_children = vec![item("Other chapter", Some(1), false, vec![]), item("Résumé results", Some(2), false, vec![])];
        let info = DocInfo {
            outline: vec![
                item("Unrelated", Some(0), false, vec![]),
                item("Reports", Some(0), false, reports_children),
                item("Untitled", Some(0), false, vec![]),
            ],
            ..Default::default()
        };
        let mut open = opened_as_filed(&info.outline);
        let mut cache = None;
        let doc_id = pdfcraft_engine::DocId(7);

        let key0 = BookmarksCacheKey { doc_id, generation: 1, reload_generation: 0, open_gen: 0, query: "", locale: "en", kept_rename: None };
        let first = ensure_bookmarks_cache(&mut cache, &info, &open, &key0);
        assert_eq!(first.len(), 3);
        let rev0 = first.revision;

        // Same key reuses the cached flattened rows with identical revision.
        let again = ensure_bookmarks_cache(&mut cache, &info, &open, &key0);
        assert_eq!(again.revision, rev0);

        // Opening "Reports" and bumping `open_gen` reveals its two children.
        open.set(&vec![1], true);
        let key1 = BookmarksCacheKey { open_gen: 1, ..key0 };
        let expanded = ensure_bookmarks_cache(&mut cache, &info, &open, &key1);
        assert_eq!(expanded.len(), 5);
        assert_ne!(expanded.revision, rev0);

        // Accent- and case-folded search keeps matching leaf + its ancestor, even when collapsed.
        open.set(&vec![1], false);
        let key_search = BookmarksCacheKey { open_gen: 2, query: "RÉSUMÉ", ..key1 };
        let filtered = ensure_bookmarks_cache(&mut cache, &info, &open, &key_search);
        let titles: Vec<&str> = filtered.rows.iter().map(|r| r.title.as_ref()).collect();
        assert_eq!(titles, ["Reports", "Résumé results"]);
        assert_eq!(filtered.index_of(&Arc::<[usize]>::from([1, 1])), Some(1));

        // A newly added row being renamed stays visible during search even when it does not match.
        let key_rename = BookmarksCacheKey { kept_rename: Some(&[2]), ..key_search };
        let with_rename = ensure_bookmarks_cache(&mut cache, &info, &open, &key_rename);
        let titles: Vec<&str> = with_rename.rows.iter().map(|r| r.title.as_ref()).collect();
        assert_eq!(titles, ["Reports", "Résumé results", "Untitled"]);
    }

    #[test]
    fn follow_index_matches_nested_and_same_page_bookmarks_and_expands_ancestors() {
        let page_info = PageInfo { width: 612.0, height: 792.0, label: String::new(), crop: [0.0, 0.0, 612.0, 792.0], rotation: 0 };
        let mut mid_dest_item = item("2.1.2 Lower Half", Some(4), false, vec![]);
        mid_dest_item.view = DestView::Xyz { left: None, top: Some(320.0), zoom: None };
        let mut top_dest_item = item("2.1.1 Upper Half", Some(4), false, vec![]);
        top_dest_item.view = DestView::Xyz { left: None, top: Some(740.0), zoom: None };

        let info = DocInfo {
            pages: vec![page_info; 6],
            outline: vec![
                item("Part I", Some(1), false, vec![item("1.1 Intro", Some(2), false, vec![])]),
                item("Part II", None, false, vec![item("2.1 Registers", Some(4), false, vec![top_dest_item, mid_dest_item])]),
            ],
            ..Default::default()
        };

        let index = OutlineFollowIndex::build(pdfcraft_engine::DocId(1), 1, 0, &info);
        assert_eq!(index.match_position(0, 0.0), None, "cover page before first bookmark");
        assert_eq!(index.match_position(1, 0.0).as_deref(), Some(&[0][..]));
        assert_eq!(index.match_position(3, 0.0).as_deref(), Some(&[0, 0][..]), "page between sections stays on prior child");
        assert_eq!(index.match_position(4, 0.0).as_deref(), Some(&[1, 0, 0][..]), "top of page 5 matches upper child");
        assert_eq!(index.match_position(4, 0.65).as_deref(), Some(&[1, 0, 1][..]), "scrolled down page 5 matches lower child");
        assert_eq!(index.match_position(5, 0.0).as_deref(), Some(&[1, 0, 1][..]));

        let mut open = opened_as_filed(&info.outline);
        assert!(!open.is_open(&vec![1]));
        assert!(!open.is_open(&vec![1, 0]));
        assert!(expand_ancestors(&mut open, &[1, 0, 1]), "opens collapsed parent and grandparent");
        assert!(open.is_open(&vec![1]));
        assert!(open.is_open(&vec![1, 0]));
        assert!(!expand_ancestors(&mut open, &[1, 0, 1]), "second call is a no-op");
    }
}
