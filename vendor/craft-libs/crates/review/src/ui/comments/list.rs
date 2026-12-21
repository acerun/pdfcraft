//! The card collection: row keys, the rows' source and [`CommentList`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use craft_behavior::{DisplayOrder, ItemSource, Metrics, Selection, SpanLayout};
use craft_ui::contract::{
    ActivateOn, Bind, BindMut, Collection, CollectionProps, CollectionResponse, Common, Component, ContainerProps, Cx, ItemOutput, NoValue, Outcome,
    Props as _, Role, SelectMode, Sizing,
};
use craft_ui::runtime::env::Label;
use craft_ui::style::{ComponentStyle, StyleCx};
use egui::Response;

use super::CommentsWords;
use super::row::CommentRow;
use crate::comments::{CommentThread, ThreadId};
use crate::ui::annotate::AnnotateWords;

/// The key of a row of the card collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CardKey {
    /// The heading at this position among the headings.
    Group(usize),
    /// The card of this thread.
    Thread(ThreadId),
}

/// One row of the card collection's source (owned so projections cache across passes).
pub(super) enum RowEntry {
    Group { title: String, count: String, page: Option<usize>, open: bool },
    Card { thread: usize, depth: usize },
}

/// Cached row projection shared across passes via `Arc`.
pub(super) struct ProjectedRows {
    pub(super) entries: Vec<(CardKey, RowEntry)>,
    pub(super) index_by_key: HashMap<CardKey, usize>,
    pub(super) group_pages: Vec<Option<usize>>,
    /// Retains resolved word sets while cached so pointer-identity cache keys cannot suffer ABA reuse.
    _words: Option<(Arc<CommentsWords>, Arc<AnnotateWords>)>,
}

impl ProjectedRows {
    /// Builds a cached projection with O(1) key lookup.
    pub(super) fn new(
        entries: Vec<(CardKey, RowEntry)>,
        group_pages: Vec<Option<usize>>,
        words: Option<(Arc<CommentsWords>, Arc<AnnotateWords>)>,
    ) -> Self {
        let mut index_by_key = HashMap::with_capacity(entries.len());
        for (at, (key, _)) in entries.iter().enumerate() {
            index_by_key.entry(*key).or_insert(at);
        }
        Self { entries, index_by_key, group_pages, _words: words }
    }
}

/// The shown threads, under their headings, as the collection's source.
pub(super) struct Rows<'a> {
    pub(super) threads: &'a [CommentThread],
    pub(super) projected: Arc<ProjectedRows>,
}

impl<'a> Rows<'a> {
    /// Looks up a projected card's thread by `id` in O(1).
    pub(super) fn thread(&self, id: ThreadId) -> Option<&'a CommentThread> {
        let &at = self.projected.index_by_key.get(&CardKey::Thread(id))?;
        match self.projected.entries.get(at)? {
            (_, RowEntry::Card { thread, .. }) => self.threads.get(*thread),
            _ => None,
        }
    }
}

impl DisplayOrder<CardKey> for Rows<'_> {
    fn len(&self) -> usize {
        self.projected.entries.len()
    }

    fn key(&self, at: usize) -> CardKey {
        self.projected.entries[at].0
    }

    fn index_of(&self, key: &CardKey) -> Option<usize> {
        self.projected.index_by_key.get(key).copied()
    }

    fn depth(&self, at: usize) -> usize {
        match &self.projected.entries[at].1 {
            RowEntry::Group { .. } => 0,
            RowEntry::Card { depth, .. } => *depth,
        }
    }

    fn has_children(&self, at: usize) -> bool {
        matches!(self.projected.entries[at].1, RowEntry::Group { .. })
    }

    fn open(&self, at: usize) -> bool {
        matches!(self.projected.entries[at].1, RowEntry::Group { open: true, .. })
    }

    fn text(&self, at: usize) -> Option<Cow<'_, str>> {
        match &self.projected.entries[at].1 {
            RowEntry::Group { title, .. } => Some(Cow::Borrowed(title.as_str())),
            RowEntry::Card { thread, .. } => {
                self.threads.get(*thread).and_then(|thread| thread.messages.first()).map(|message| Cow::Borrowed(message.text.as_str()))
            }
        }
    }
}

impl ItemSource<CardKey> for Rows<'_> {}

/// What a card reports; the panel applies it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CardEvent {
    /// A "..." button was pressed: the menu of message `index` hangs from `anchor`.
    /// The checkmark button was pressed.
    Mark { thread: ThreadId, marked: bool },
    /// The Resolve (`resolved`) or Reopen button of a balloon card was pressed.
    Resolve { thread: ThreadId, resolved: bool },
    /// The Delete button of a balloon card was pressed: the whole thread goes.
    Delete { thread: ThreadId },
    /// The inline editor's text changed.
    EditText(String),
    /// The inline editor's Post.
    EditPost,
    /// The inline editor was cancelled.
    EditCancel,
    /// The reply box of `thread`'s card changed to `text`.
    ReplyText { thread: ThreadId, text: String },
    /// The reply box of `thread`'s card was posted.
    ReplyPost { thread: ThreadId },
}

/// What a card row returns.
#[non_exhaustive]
pub(crate) struct RowOut {
    pub(super) response: Response,
    pub(super) events: Vec<CardEvent>,
}

impl Outcome for RowOut {
    type Value = NoValue;

    fn response(&self) -> &Response {
        &self.response
    }
}

impl ItemOutput<Vec<CardEvent>> for RowOut {
    fn into_event(self) -> Option<Vec<CardEvent>> {
        (!self.events.is_empty()).then_some(self.events)
    }
}

/// The card collection: a tree whose headings fold their cards.
#[derive(craft_ui::contract::Component, craft_ui::contract::Props)]
#[component(collection)]
pub(crate) struct CommentList<'a> {
    #[common]
    common: Common,
    #[container]
    props: ContainerProps,
    items: CollectionProps,
    selection: Option<Bind<'a, Selection<CardKey>>>,
    grouped: bool,
    /// The row to scroll into view this pass; the caller sends it in one pass only.
    #[prop(name = "revealing", vis = "pub(crate)")]
    reveal: Option<CardKey>,
}

impl<'a> CommentList<'a> {
    /// The list named `label` over the caller's `selection` (the list keeps its own when `None`); `grouped` lists the
    /// cards under headings; `mode` is how a click selects.
    pub(crate) fn new(label: impl Into<Label>, selection: Option<Bind<'a, Selection<CardKey>>>, grouped: bool, mode: SelectMode) -> Self {
        CommentList {
            common: Common::new(),
            props: ContainerProps::new().sizing(Sizing::Fill),
            items: CollectionProps::new().select(mode).activate(ActivateOn::Click),
            selection,
            grouped,
            reveal: None,
        }
        .label(label)
    }
}

/// The style of the list: no look of its own.
#[derive(Clone, Debug, Default, PartialEq, ComponentStyle)]
#[non_exhaustive]
pub(crate) struct CommentListStyle {
    #[style(metrics)]
    metrics: Metrics,
}

impl Component for CommentList<'_> {
    const ROLE: Role = Role::TREE;
    type Style = CommentListStyle;
    type Output = CollectionResponse<CardKey, Vec<CardEvent>>;

    fn style(_: &StyleCx<'_>, _: CommentListStyleKey) -> CommentListStyle {
        CommentListStyle::default()
    }

    fn finish(self, mut cx: Cx<'_, Self>) -> Self::Output {
        cx.collection_response()
    }
}

impl Collection for CommentList<'_> {
    type Key = CardKey;
    type ItemLayout = SpanLayout;
    type Selection = Selection<CardKey>;
    type Item<'r> = CommentRow<'r>;
    type ItemEvent = Vec<CardEvent>;

    fn items(&self) -> &CollectionProps {
        &self.items
    }

    fn selection(&mut self) -> Option<BindMut<'_, Selection<CardKey>>> {
        self.selection.as_mut().map(Bind::reborrow)
    }

    fn reveal(&self) -> Option<&CardKey> {
        self.reveal.as_ref()
    }

    fn reveal_centered(&self) -> bool {
        true
    }

    fn item_layout(&self, source: &dyn ItemSource<CardKey>, width: f32, cx: &StyleCx<'_>) -> SpanLayout {
        let layout = SpanLayout::sized(source, width, cx.control().height);
        if self.grouped { layout.tree() } else { layout }
    }
}
