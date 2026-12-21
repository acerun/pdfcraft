//! The Comments panel: a header with the count, search, sort and filter menus, the add box and the cards.
//!
//! ```ignore
//! let out = CommentsPanel::new("Comments", &threads, &mut state).now(unix_seconds).show(ui);
//! for edit in out.edits {
//!     match edit {
//!         CommentEdit::Add { text } => doc.add_note(text),
//!         CommentEdit::Select(threads) => doc.select(threads),
//!         _ => {}
//!     }
//! }
//! ```

pub(crate) mod list;
mod menus;
pub(crate) mod row;
#[cfg(feature = "suite")]
pub(crate) mod stories;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use craft_behavior::{IconId, Selection, Value};
use craft_i18n::{DateLength, DateStyle, DateTime, TimePrecision, TimeZone};
use craft_ui::contract::{
    Bind, BodyCx, CollectionEvent, Entry, ItemCx, ItemOpener, MemoKey, MemoProps, NoValue, Outcome, Pattern, SelectMode, Show as _,
    ShowCollection as _, ShowContainer as _,
};
use craft_ui::display::{Shade, Text};
use craft_ui::layout_components::{Row, Stack};
use craft_ui::notices::{Notice, NoticeIcon, NoticeLayout};
use craft_ui::primitives::{IconSpec, SubmitKey};
use craft_ui::runtime::env::{AgeStyle, Env, EnvView, Label};
use craft_ui::style::TypeRole;
use craft_ui::text::TextField;
use egui::{Pos2, Response, Ui};

use super::annotate::{AnnotateWords, PALETTE};
use crate::annotate::AnnotationKind;
use crate::comments::{CommentAnchor, CommentFilter, CommentSort, CommentThread, PageOrder, ReviewStatus, ThreadId, matches, sort_threads};

use list::{CardKey, CommentList, ProjectedRows, RowEntry, Rows};
use menus::{card_menu, filter_menu, pages_menu, sort_menu};
pub use menus::{comments_filter_menu, comments_more_menu};
use row::MORE;

pub(super) use list::CardEvent;
pub(super) use row::{CardActions, CommentRow};

/// Ages under this many seconds (one week) read relative; older ones read as a date.
pub(crate) const AGE_SHOWN_AS_DATE: u64 = 7 * 24 * 60 * 60;

/// The rows of a reply box.
const REPLY_LINES: usize = 1;

/// The rows of an inline editor.
const EDIT_LINES: usize = 3;

craft_ui::words! {
    /// The panel's words, English by default.
    #[non_exhaustive]
    pub struct CommentsWords {
        title: template "comments.title" = "Comments {n}";
        replies: count "comments.replies" = "{n} reply" | "{n} replies";
        search: "comments.search" = "Search comments";
        sort_by: template "comments.sortBy" = "Sort by: {sort}";
        sort_page: "comments.sortPage" = "Page";
        sort_author: "comments.sortAuthor" = "Author";
        sort_date: "comments.sortDate" = "Date";
        sort_type: "comments.sortType" = "Type";
        sort_color: "comments.sortColor" = "Color";
        add_comment: "comments.add" = "Add a comment";
        reply: "comments.reply" = "Add a reply";
        post: "comments.post" = "Post";
        save: "comments.save" = "Save";
        cancel: "comments.cancel" = "Cancel";
        more: "comments.more" = "More";
        edit: "comments.edit" = "Edit";
        set_status: "comments.setStatus" = "Set status";
        delete: "comments.delete" = "Delete";
        reply_button: "comments.replyButton" = "Reply";
        resolve: "comments.resolve" = "Resolve";
        reopen: "comments.reopen" = "Reopen";
        resolved: "comments.resolved" = "Resolved";
        dated_state: template "comments.datedState" = "{when} · {state}";
        reply_line: template "comments.replyLine" = "↳ {author}: {text}";
        copy_text: "comments.copyText" = "Copy text";
        mark: "comments.mark" = "Mark with checkmark";
        unmark: "comments.unmark" = "Remove checkmark";
        marked: "comments.marked" = "Marked";
        locked: "comments.locked" = "Locked";
        unknown_author: "comments.unknownAuthor" = "Unknown author";
        page: template "comments.page" = "Page {label}";
        slide: template "comments.slide" = "Slide {label}";
        card_name: template "comments.cardName" = "{author}: {text}";
        reviewer_status: template "comments.reviewerStatus" = "{reviewer}: {status}";
        plain_kind: "comments.plainKind" = "Comment";
        no_color: "comments.noColor" = "No color";
        no_match: "comments.noMatch" = "No comments match.";
        filter: "comments.filter" = "Filter comments";
        filter_type: "comments.filterType" = "Type";
        filter_author: "comments.filterAuthor" = "Author";
        filter_status: "comments.filterStatus" = "Status";
        filter_color: "comments.filterColor" = "Color";
        filter_check: "comments.filterCheck" = "Checkmark";
        checked: "comments.checked" = "Checked";
        unchecked: "comments.unchecked" = "Unchecked";
        show_all: "comments.showAll" = "Show all";
        pages_menu: "comments.pagesMenu" = "Pages";
        collapse_all: "comments.collapseAll" = "Collapse all pages";
        expand_all: "comments.expandAll" = "Expand all pages";
        status_none: "comments.statusNone" = "None";
        accepted: "comments.accepted" = "Accepted";
        rejected: "comments.rejected" = "Rejected";
        cancelled: "comments.cancelled" = "Cancelled";
        completed: "comments.completed" = "Completed";
        empty: "comments.empty" = "No comments yet.";
        empty_hint: "comments.emptyHint" = "Pick an annotation tool, or type above.";
        sort_heading: "comments.sortHeading" = "Sort by";
    }
}

/// What the panel keeps between passes; the app keeps one per document window.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CommentsPanelState {
    /// The search box text; threads match through [`matches`](fn@matches).
    pub search: String,
    /// The active sort.
    pub sort: CommentSort,
    /// What the filter menu hides.
    pub filter: CommentFilter,
    /// The pages whose group is folded under the Page sort.
    pub collapsed_pages: Vec<usize>,
    /// The selected threads; the first is the lead, whose card shows the reply box.
    pub selected: Selection<ThreadId>,
    /// The search box is open.
    pub search_open: bool,
    /// The thread the next `show` reveals, once.
    revealing: Option<ThreadId>,
    /// The message being edited inline: (thread, message index, text). [`edit`](Self::edit) opens it.
    pub editing: Option<(ThreadId, usize, String)>,
    /// The selected card's reply draft.
    pub reply: String,
    /// The "Add a comment" box's draft.
    pub new_comment: String,
}

/// Where a message's text starts and how wide a line of it may be.
#[derive(Clone, Copy)]
struct Line {
    at: Pos2,
    room: f32,
}

impl CommentsPanelState {
    /// Selects only `thread`, and has the next `show` unfold its page group and scroll its card into view: for a
    /// comment the app selected elsewhere (on the page, or just added), whose card must be drawn.
    pub fn reveal(&mut self, thread: ThreadId) {
        set_selection(self, Selection::single(thread));
        self.revealing = Some(thread);
    }

    /// Opens the inline editor on message `index` of `thread` (0: the comment) with `text`: for an editor the app
    /// opens (a new comment's note), as a double click on a card or the message menu's Edit opens one. Like every
    /// inline editor, it takes the keyboard in the pass its card first shows it, once.
    pub fn edit(&mut self, thread: ThreadId, index: usize, text: impl Into<String>) {
        self.editing = Some((thread, index, text.into()));
    }
}

/// What the panel asks of the app.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CommentEdit {
    /// "Add a comment": a sticky note on the current page.
    #[non_exhaustive]
    Add {
        /// The comment text.
        text: String,
    },
    /// Reply to a thread.
    #[non_exhaustive]
    Reply {
        #[allow(missing_docs)]
        thread: ThreadId,
        /// The reply text.
        text: String,
    },
    /// Message `index` (0: the comment) edited.
    #[non_exhaustive]
    Edit {
        #[allow(missing_docs)]
        thread: ThreadId,
        /// Message index; 0 is the comment.
        index: usize,
        /// The new text.
        text: String,
    },
    /// Message `index` deleted; 0 deletes the thread.
    #[non_exhaustive]
    Delete {
        #[allow(missing_docs)]
        thread: ThreadId,
        /// Message index; 0 deletes the whole thread.
        index: usize,
    },
    /// Set a thread's review status; the app records it for its current user.
    #[non_exhaustive]
    SetStatus {
        #[allow(missing_docs)]
        thread: ThreadId,
        #[allow(missing_docs)]
        status: ReviewStatus,
    },
    /// Set or clear a thread's checkmark.
    #[non_exhaustive]
    Mark {
        #[allow(missing_docs)]
        thread: ThreadId,
        #[allow(missing_docs)]
        marked: bool,
    },
    /// The selected cards changed, the lead first: the app selects the annotations on the page and scrolls to the
    /// lead's.
    Select(Vec<ThreadId>),
    /// Copy text of message `index`; the app puts it on the clipboard.
    #[non_exhaustive]
    CopyText {
        #[allow(missing_docs)]
        thread: ThreadId,
        /// Message index.
        index: usize,
    },
    /// The viewer's reaction `emoji` on message `index` toggled (the thread popover).
    #[non_exhaustive]
    React {
        #[allow(missing_docs)]
        thread: ThreadId,
        /// Message index.
        index: usize,
        /// The reaction emoji.
        emoji: String,
    },
    /// Figma's resolve (`true`) or reopen (`false`).
    #[non_exhaustive]
    Resolve {
        #[allow(missing_docs)]
        thread: ThreadId,
        #[allow(missing_docs)]
        resolved: bool,
    },
    /// The app puts a link to the thread on the clipboard.
    #[non_exhaustive]
    CopyLink {
        #[allow(missing_docs)]
        thread: ThreadId,
    },
    /// The viewer's read state of the thread cleared.
    #[non_exhaustive]
    MarkUnread {
        #[allow(missing_docs)]
        thread: ThreadId,
    },
}

/// "5 min ago" under a week, then the date; nothing for `then` 0, a message or version that carries no date.
pub(crate) fn age_text(env: &EnvView<'_>, then: i64, now: i64) -> String {
    if then == 0 {
        return String::new();
    }
    let age = now.saturating_sub(then).max(0).unsigned_abs();
    if age < AGE_SHOWN_AS_DATE {
        env.relative_age(age, AgeStyle::Short)
    } else {
        env.dates().format(DateTime::from_unix(then, TimeZone::Local), DateStyle::DATE)
    }
}

/// The date and time to the second, whatever the age, as the [`CommentsForm::Replies`] cards write it; nothing for
/// `then` 0.
pub(crate) fn date_time_text(env: &EnvView<'_>, then: i64) -> String {
    if then == 0 {
        return String::new();
    }
    let style = DateStyle { date: Some(DateLength::Medium), time: Some(TimePrecision::Seconds) };
    env.dates().format(DateTime::from_unix(then, TimeZone::Local), style)
}

/// The host's own menu rows for a thread's message at an index.
type HostRows<'a, H> = Box<dyn Fn(&CommentThread, usize) -> Vec<Entry<H>> + 'a>;

/// The host's callback mapping a page index to its displayed label.
type PageLabelFn<'a> = dyn Fn(usize) -> String + 'a;

/// A grouped comment list with full editing controls or the [`CommentsForm::Replies`] form's reply actions.
///
/// - Header ([`CommentsHeader::Own`]) "Comments N" with "N replies" under it, search, the Sort by menu, the funnel
///   menu ([`CommentFilter`]: Type, Author, Status, Color, Checkmark rows that hide what they name) and, under the
///   Page sort, a menu with Collapse all pages and Expand all pages. Under [`CommentsHeader::Hosted`] the host draws
///   the header and places [`comments_more_menu`] and [`comments_filter_menu`]; the panel shows the search box while
///   [`CommentsPanelState::search_open`]. A search or filter that leaves nothing shows "No comments match."
/// - "Add a comment" box: a field whose Enter posts a sticky note.
/// - Cards in one collection, grouped under headings by [`sort_threads`]; under the Page sort a
///   heading names the page, shows the count of the page's comments before filtering and folds its
///   cards. A card shows the kind's icon, author, age (relative under a week, then the date), the
///   text, a badge per reviewer's status, the checkmark, a lock icon and the replies, each with its own "..." menu.
/// - Selected cards have the highlight; the lead (the first selected) has the accent bar, the reply box and "..."
///   (Edit, Set status, Delete, then the host's [`card_rows`](CommentsPanel::card_rows)). Locked threads and
///   `read_only` hide the editing items. A double click on a card edits its comment in place; an inline editor
///   takes the keyboard in the pass it opens. A new lead drops the reply draft and the edit of another thread; a
///   card made the lead again keeps its own edit draft.
/// - Keyboard: Up and Down move between cards (selecting them), Enter puts the focus in the lead card's reply box,
///   the [`reply_submit`](CommentsPanel::reply_submit) key in the reply box and Cmd+Enter (Ctrl+Enter off macOS) in
///   an inline editor post, Escape in a control of a card returns to the card.
///
/// ```ignore
/// let out = CommentsPanel::new("Comments", &threads, &mut state).now(now).show(ui);
/// ```
#[must_use = "show the panel with `show`"]
#[derive(Pattern)]
#[pattern(probe(CommentsPanel<'static, NoHostRow>))]
pub struct CommentsPanel<'a, H: Value = NoHostRow> {
    label: Label,
    threads: &'a [CommentThread],
    state: &'a mut CommentsPanelState,
    read_only: bool,
    now: i64,
    revision: Option<u64>,
    page_label: Option<Box<PageLabelFn<'a>>>,
    header: CommentsHeader,
    form: CommentsForm,
    page_order: PageOrder,
    reply_submit: SubmitKey,
    select_mode: SelectMode,
    host_rows: Option<HostRows<'a, H>>,
}

/// The host row type of a panel whose cards' menus take no host rows: it has no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NoHostRow {}

/// Who draws the panel's header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommentsHeader {
    /// The panel draws its own header.
    #[default]
    Own,
    /// The host draws the header, placing [`comments_more_menu`] and [`comments_filter_menu`].
    Hosted,
}

/// The comments panel's editing controls and empty notice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommentsForm {
    /// The full add, edit and menu controls.
    #[default]
    Full,
    /// Every editable card carries its own reply box (the submit key posts), Resolve or Reopen, and Delete, without
    /// an add box or inline editing. A card is a filled surface: the author's face on the accent, the date and time
    /// (with "Resolved" on a resolved thread), the comment, and each reply as a "↳ author: text" line.
    /// An empty panel shows its whole empty message alone; read-only hides editing controls.
    /// Slide anchors use a translated slide heading with the caller's page label; headings neither fold nor count.
    Replies,
}

impl<'a> CommentsPanel<'a> {
    /// The panel named `label` over `threads`. The edits carry only the text; the app signs new
    /// comments with its own identity.
    pub fn new(label: impl Into<Label>, threads: &'a [CommentThread], state: &'a mut CommentsPanelState) -> Self {
        CommentsPanel {
            label: label.into(),
            threads,
            state,
            read_only: false,
            now: 0,
            revision: None,
            page_label: None,
            header: CommentsHeader::Own,
            form: CommentsForm::Full,
            page_order: PageOrder::default(),
            reply_submit: SubmitKey::default(),
            select_mode: SelectMode::Single,
            host_rows: None,
        }
    }

    /// The rows a card's menu appends behind a separator, from the thread and the card's message index; a row the
    /// user picks is reported as `CommentsPanelOutput::host`.
    pub fn card_rows<H: Value>(self, rows: impl Fn(&CommentThread, usize) -> Vec<Entry<H>> + 'a) -> CommentsPanel<'a, H> {
        let CommentsPanel {
            label,
            threads,
            state,
            read_only,
            now,
            revision,
            page_label,
            header,
            form,
            page_order,
            reply_submit,
            select_mode,
            host_rows: _,
        } = self;
        CommentsPanel {
            label,
            threads,
            state,
            read_only,
            now,
            revision,
            page_label,
            header,
            form,
            page_order,
            reply_submit,
            select_mode,
            host_rows: Some(Box::new(rows)),
        }
    }
}

impl<'a, H: Value> CommentsPanel<'a, H> {
    /// Chooses the panel's form, keeping the full controls by default.
    pub fn form(mut self, form: CommentsForm) -> Self {
        self.form = form;
        self
    }

    /// Who draws the header.
    pub fn header(mut self, header: CommentsHeader) -> Self {
        self.header = header;
        self
    }

    /// How threads on one page are ordered under the Page sort.
    pub fn page_order(mut self, order: PageOrder) -> Self {
        self.page_order = order;
        self
    }

    /// The key that submits the reply box; an inline editor keeps `CommandEnter`.
    pub fn reply_submit(mut self, key: SubmitKey) -> Self {
        self.reply_submit = key;
        self
    }

    /// How a click selects cards.
    pub fn select_mode(mut self, mode: SelectMode) -> Self {
        self.select_mode = mode;
        self
    }

    /// No posting or editing (a document that forbids comments).
    pub fn read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }

    /// The current time in Unix seconds, which the ages count from.
    pub fn now(mut self, unix_seconds: i64) -> Self {
        self.now = unix_seconds;
        self
    }

    /// A caller-supplied revision for `threads` (and `page_label` outputs). When set, the panel keys its cached
    /// sorted, filtered and grouped rows on this revision in O(1) instead of fingerprinting every thread each pass.
    pub fn revision(mut self, revision: u64) -> Self {
        self.revision = Some(revision);
        self
    }

    /// The text of a page heading's `{label}`, from the page stored in the anchor (page labels
    /// such as "iv" or "A-3"); that page itself by default.
    pub fn page_label(mut self, label: impl Fn(usize) -> String + 'a) -> Self {
        self.page_label = Some(Box::new(label));
        self
    }
}

/// What the Comments panel did this pass.
#[must_use]
#[non_exhaustive]
pub struct CommentsPanelOutput<H = NoHostRow> {
    /// The panel's response.
    pub response: Response,
    /// This pass's edits, in order.
    pub edits: Vec<CommentEdit>,
    /// The host row picked in a card's menu: the thread, the card's message index and the row.
    pub host: Option<(ThreadId, usize, H)>,
}

impl<H: Value> Outcome for CommentsPanelOutput<H> {
    type Value = NoValue;

    fn response(&self) -> &Response {
        &self.response
    }
}

/// What a row of the filter menu does.
#[derive(Clone)]
enum FilterRow {
    Type(Option<AnnotationKind>),
    Author(String),
    Status(ReviewStatus),
    Color(Option<[u8; 3]>),
    Check(bool),
    ShowAll,
}

/// What a row of a card's menu does.
#[derive(Clone, Copy)]
enum CardMenu {
    Edit,
    Status(ReviewStatus),
    Copy,
    Delete,
    /// The host row at this index of the card's host rows.
    Host(usize),
}

/// Adds `value` to `list`, or takes it out when it is there.
fn toggle<T: PartialEq>(list: &mut Vec<T>, value: T) {
    match list.iter().position(|item| *item == value) {
        Some(at) => {
            list.remove(at);
        }
        None => list.push(value),
    }
}

/// Makes `next` the selection; true when its threads changed. A new lead drops the reply draft, which belongs to the
/// old lead's card, and an edit of another thread; an edit of the new lead itself stays, so a draft the app could not
/// write back (a document that refused it) is there again when its card leads again.
fn set_selection(state: &mut CommentsPanelState, next: Selection<ThreadId>) -> bool {
    let changed = next.items != state.selected.items;
    if next.lead != state.selected.lead {
        state.reply.clear();
        let kept = state.editing.as_ref().is_some_and(|(editing, ..)| Some(*editing) == next.lead);
        if !kept {
            state.editing = None;
        }
    }
    state.selected = next;
    changed
}

/// The card collection's selection of the threads in `selected`, in its order.
fn card_selection(selected: &Selection<ThreadId>) -> Selection<CardKey> {
    Selection::new(
        selected.items.iter().copied().map(CardKey::Thread).collect(),
        selected.lead.map(CardKey::Thread),
        selected.anchor.map(CardKey::Thread),
    )
}

/// The threads the collection's `selection` holds, headings left out.
fn thread_selection(selection: &Selection<CardKey>) -> Selection<ThreadId> {
    let thread = |key: &CardKey| match key {
        CardKey::Thread(id) => Some(*id),
        CardKey::Group(_) => None,
    };
    Selection::new(
        selection.items.iter().filter_map(thread).collect(),
        selection.lead.as_ref().and_then(thread),
        selection.anchor.as_ref().and_then(thread),
    )
}

/// The selected threads in the order [`CommentEdit::Select`] reports them: the lead first.
fn lead_first(selected: &Selection<ThreadId>) -> Vec<ThreadId> {
    let mut items = selected.items.clone();
    if let Some(lead) = selected.lead
        && let Some(at) = items.iter().position(|id| *id == lead)
    {
        let lead = items.remove(at);
        items.insert(0, lead);
    }
    items
}

fn status_label(words: &CommentsWords, status: ReviewStatus) -> &Label {
    match status {
        ReviewStatus::None => &words.status_none,
        ReviewStatus::Accepted => &words.accepted,
        ReviewStatus::Rejected => &words.rejected,
        ReviewStatus::Cancelled => &words.cancelled,
        ReviewStatus::Completed => &words.completed,
    }
}

/// A label colour's name when it is one of the toolbar's palette colours, else its hex.
fn color_name(kinds: &AnnotateWords, color: [u8; 3]) -> String {
    match PALETTE.iter().position(|swatch| *swatch == color) {
        Some(at) => kinds.palette_color(at).to_owned(),
        None => format!("#{:02X}{:02X}{:02X}", color[0], color[1], color[2]),
    }
}

/// The reader's name of a thread's kind.
fn kind_name(words: &CommentsWords, kinds: &AnnotateWords, kind: Option<AnnotationKind>) -> String {
    kind.map_or_else(|| words.plain_kind.as_str().to_owned(), |kind| kinds.kind(kind).to_owned())
}

/// A group heading's title, with its page under the Page sort.
type Heading = (String, Option<usize>);

/// Lightweight non-cryptographic 64-bit FxHash-style accumulator for zero-allocation fallback fingerprinting.
struct FastHash(u64);

impl FastHash {
    const SEED: u64 = 0x517c_c1b7_2722_0a95;

    const fn new() -> Self {
        Self(0)
    }

    fn word(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(Self::SEED);
    }

    fn str(&mut self, text: &str) {
        let bytes = text.as_bytes();
        self.word(bytes.len() as u64);
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(chunk);
            self.word(u64::from_le_bytes(buf));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.word(u64::from_le_bytes(buf));
        }
    }

    const fn finish(self) -> u64 {
        self.0
    }
}

fn hash_anchor(hash: &mut FastHash, anchor: &CommentAnchor) {
    match anchor {
        CommentAnchor::Page { page, at } => {
            hash.word(0);
            hash.word(*page as u64);
            hash.word(at[1].to_bits());
        }
        CommentAnchor::Canvas { at, .. } => {
            hash.word(1);
            hash.word(at[1].to_bits());
        }
        CommentAnchor::Slide { slide, at } => {
            hash.word(2);
            hash.word(*slide as u64);
            hash.word(u64::from(at.is_some()));
            hash.word(at.map_or(0, |at| at[1].to_bits()));
        }
        CommentAnchor::Time { seconds } => {
            hash.word(3);
            hash.word(seconds.to_bits());
        }
    }
}

fn hash_thread_meta(hash: &mut FastHash, thread: &CommentThread, query_active: bool) {
    hash.word(thread.id.0);
    hash_anchor(hash, &thread.anchor);
    hash.word(thread.kind.map_or(0, |kind| 1 + kind as u64));
    let color = thread.color.map_or(0, |[r, g, b]| 1 | (u64::from(r) << 8) | (u64::from(g) << 16) | (u64::from(b) << 24));
    hash.word(color);
    hash.word(u64::from(thread.marked));
    hash.word(thread.statuses.len() as u64);
    for reviewer in &thread.statuses {
        hash.word(reviewer.status as u64);
        if query_active {
            hash.str(&reviewer.text);
        }
    }
    match thread.messages.first() {
        Some(first) => {
            hash.word(1);
            hash.str(&first.author);
            hash.word(first.created as u64);
            hash.word(u64::from(first.modified.is_some()));
            hash.word(first.modified.unwrap_or(0) as u64);
        }
        None => hash.word(0),
    }
    if query_active {
        hash.word(thread.messages.len() as u64);
        for message in &thread.messages {
            hash.str(&message.author);
            hash.str(&message.text);
        }
        hash.word(thread.reply_statuses.len() as u64);
        for reviewer in &thread.reply_statuses {
            hash.str(&reviewer.text);
        }
    }
}

/// Fast fallback fingerprint over every field of `threads` (and distinct custom page labels under Page sort) that
/// affects sorting, filtering, search matching or grouping when the caller did not supply `.revision(...)`.
fn threads_fingerprint<'a>(threads: &[CommentThread], query_active: bool, page_label: Option<&PageLabelFn<'a>>) -> u64 {
    let mut hash = FastHash::new();
    hash.word(threads.len() as u64);
    let mut last_page = None;
    let mut seen_pages = HashSet::new();
    for thread in threads {
        hash_thread_meta(&mut hash, thread, query_active);
        if let Some(label_fn) = page_label
            && let Some(page) = thread.anchor.page()
            && last_page != Some(page)
        {
            last_page = Some(page);
            if seen_pages.insert(page) {
                hash.word(page as u64);
                hash.str(&label_fn(page));
            }
        }
    }
    hash.finish()
}

/// Cache key for [`ProjectedRows`], feeding `BodyCx::derived`.
struct CommentRowsKey<'a> {
    revision: Option<u64>,
    fingerprint: u64,
    threads_len: usize,
    sort: CommentSort,
    page_order: PageOrder,
    form: CommentsForm,
    filter: &'a CommentFilter,
    query: &'a str,
    collapsed: &'a [usize],
    has_custom_page_label: bool,
    words_ptr: usize,
    kinds_ptr: usize,
    format_gen: u64,
    host_gen: Option<u64>,
}

fn key_filter(filter: &CommentFilter, key: &mut MemoKey) {
    key.write_u32(filter.hidden_types.len() as u32);
    for kind in &filter.hidden_types {
        key.write_u32(kind.map_or(0, |kind| 1 + kind as u32));
    }
    filter.hidden_authors.key(key);
    key.write_u32(filter.hidden_statuses.len() as u32);
    for status in &filter.hidden_statuses {
        key.write_u32(*status as u32);
    }
    key.write_u32(filter.hidden_colors.len() as u32);
    for color in &filter.hidden_colors {
        color.key(key);
    }
    filter.hidden_checks.key(key);
}

impl MemoProps for CommentRowsKey<'_> {
    fn key(&self, key: &mut MemoKey) {
        self.revision.key(key);
        self.fingerprint.key(key);
        self.threads_len.key(key);
        key.write_u32(self.sort as u32);
        key.write_u32(match self.page_order {
            PageOrder::Position => 0,
            PageOrder::Document => 1,
        });
        key.write_u32(match self.form {
            CommentsForm::Full => 0,
            CommentsForm::Replies => 1,
        });
        key_filter(self.filter, key);
        self.query.key(key);
        self.collapsed.key(key);
        self.has_custom_page_label.key(key);
        self.words_ptr.key(key);
        self.kinds_ptr.key(key);
        self.format_gen.key(key);
        self.host_gen.key(key);
    }
}

/// Inputs required to build or look up a cached [`ProjectedRows`].
struct ProjectionInputs<'a, 'b> {
    threads: &'a [CommentThread],
    sort: CommentSort,
    page_order: PageOrder,
    form: CommentsForm,
    filter: &'b CommentFilter,
    query: &'b str,
    collapsed: &'b [usize],
    page_label: Option<&'b PageLabelFn<'a>>,
    words: &'b Arc<CommentsWords>,
    kinds: &'b Arc<AnnotateWords>,
    env: &'b Env,
}

/// Returns the cached [`ProjectedRows`] for `inputs`, rebuilding only when the cache key changes.
fn cached_projection(body: &BodyCx<'_>, inputs: &ProjectionInputs<'_, '_>, revision: Option<u64>) -> Arc<ProjectedRows> {
    let custom_page_label = (inputs.sort == CommentSort::Page).then_some(inputs.page_label).flatten();
    let fingerprint = match revision {
        Some(_) => 0,
        None => threads_fingerprint(inputs.threads, !inputs.query.is_empty(), custom_page_label),
    };
    let key = CommentRowsKey {
        revision,
        fingerprint,
        threads_len: inputs.threads.len(),
        sort: inputs.sort,
        page_order: inputs.page_order,
        form: inputs.form,
        filter: inputs.filter,
        query: inputs.query,
        collapsed: inputs.collapsed,
        has_custom_page_label: inputs.page_label.is_some(),
        words_ptr: Arc::as_ptr(inputs.words) as usize,
        kinds_ptr: Arc::as_ptr(inputs.kinds) as usize,
        format_gen: inputs.env.format().generation(),
        host_gen: body.env.host().map(|host| host.generation()),
    };
    body.derived(&key, || build_projection(inputs))
}

/// Filters, sorts and groups `inputs.threads` into a [`ProjectedRows`].
fn build_projection(inputs: &ProjectionInputs<'_, '_>) -> ProjectedRows {
    let kind_of = |kind: AnnotationKind| kind_name(inputs.words, inputs.kinds, Some(kind));
    let folder = (!inputs.query.is_empty()).then(|| inputs.env.folder());
    let shown: Vec<usize> = sort_threads(inputs.threads, inputs.sort, inputs.page_order, kind_of)
        .into_iter()
        .filter(|&i| inputs.threads.get(i).is_some_and(|thread| inputs.filter.shows(thread)))
        .filter(|&i| {
            folder
                .as_ref()
                .is_none_or(|folder| inputs.threads.get(i).is_some_and(|thread| matches(thread, inputs.query, folder, kind_of)))
        })
        .collect();
    if shown.is_empty() {
        return ProjectedRows::new(Vec::new(), Vec::new(), Some((Arc::clone(inputs.words), Arc::clone(inputs.kinds))));
    }
    projected_rows(inputs, &shown)
}

fn count_pages(threads: &[CommentThread]) -> BTreeMap<usize, usize> {
    let mut counts = BTreeMap::new();
    for page in threads.iter().filter_map(|thread| thread.anchor.page()) {
        *counts.entry(page).or_default() += 1;
    }
    counts
}

fn count_shown_groups(inputs: &ProjectionInputs<'_, '_>, shown: &[usize], label_of: &dyn Fn(usize) -> String) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for &index in shown {
        if let Some(thread) = inputs.threads.get(index)
            && let Some((title, _)) = group_of(inputs.words, inputs.kinds, label_of, thread, inputs.sort, inputs.form)
        {
            *counts.entry(title).or_default() += 1;
        }
    }
    counts
}

/// The list's rows: each shown thread's card under its group heading (by `sort`; none by date), with the group's
/// count, and a folded page group's heading without its cards.
fn projected_rows(inputs: &ProjectionInputs<'_, '_>, shown: &[usize]) -> ProjectedRows {
    let by_page = inputs.sort == CommentSort::Page;
    let grouped = inputs.sort != CommentSort::Date;
    let label_of = |page: usize| match inputs.page_label {
        Some(custom) => custom(page),
        None => page.to_string(),
    };
    let page_counts = if by_page { count_pages(inputs.threads) } else { BTreeMap::new() };
    let shown_counts = if grouped && !by_page { count_shown_groups(inputs, shown, &label_of) } else { BTreeMap::new() };
    let format = inputs.env.format();
    let mut entries: Vec<(CardKey, RowEntry)> = Vec::with_capacity(shown.len());
    let mut group_pages: Vec<Option<usize>> = Vec::new();
    let mut last: Option<String> = None;
    // The source lists the rows on show: a folded group keeps its heading and drops its cards.
    let mut folded = false;
    for &thread_index in shown {
        let Some(thread) = inputs.threads.get(thread_index) else {
            continue;
        };
        let heading = if grouped { group_of(inputs.words, inputs.kinds, &label_of, thread, inputs.sort, inputs.form) } else { None };
        let depth = usize::from(heading.is_some());
        if heading.is_none() {
            folded = false;
        }
        if let Some((title, page)) = heading
            && last.as_deref() != Some(title.as_str())
        {
            let count = match page {
                Some(number) if by_page => page_counts.get(&number).copied().unwrap_or_default(),
                _ => shown_counts.get(&title).copied().unwrap_or_default(),
            };
            let open = !page.is_some_and(|number| inputs.collapsed.contains(&number));
            folded = !open;
            let key = CardKey::Group(group_pages.len());
            group_pages.push(page);
            entries.push((key, RowEntry::Group { title: title.clone(), count: format.integer(count as u64), page, open }));
            last = Some(title);
        }
        if !folded {
            entries.push((CardKey::Thread(thread.id), RowEntry::Card { thread: thread_index, depth }));
        }
    }
    ProjectedRows::new(entries, group_pages, Some((Arc::clone(inputs.words), Arc::clone(inputs.kinds))))
}

struct RowBuildCx<'r> {
    words: &'r CommentsWords,
    lead: Option<ThreadId>,
    chosen: &'r [ThreadId],
    editing: Option<(ThreadId, usize, &'r str)>,
    reply: &'r str,
    read_only: bool,
    now: i64,
    form: CommentsForm,
    folds: bool,
    reply_submit: SubmitKey,
}

fn build_row<'r, 't: 'r>(
    cx: &RowBuildCx<'r>,
    source: &Rows<'t>,
    item: &mut ItemCx<'_, 'r, CardKey>,
    openers: &mut Vec<(usize, ItemOpener)>,
) -> CommentRow<'r> {
    let Some((_, entry)) = source.projected.entries.get(item.at) else {
        return CommentRow::heading(String::new(), String::new(), false, true);
    };
    match entry {
        RowEntry::Group { title, count, open, page } => CommentRow::heading(title.clone(), count.clone(), *open, !cx.folds || page.is_none()),
        RowEntry::Card { thread, .. } => {
            let Some(thread) = source.threads.get(*thread) else {
                return CommentRow::heading(String::new(), String::new(), false, true);
            };
            let name = thread
                .messages
                .first()
                .map_or_else(String::new, |first| cx.words.card_name.fill(&[("author", &first.author), ("text", &first.text)]));
            let is_lead = cx.lead == Some(thread.id);
            let editing = cx.editing.filter(|(id, ..)| *id == thread.id).map(|(_, index, text)| (index, text));
            if is_lead && cx.form == CommentsForm::Full {
                openers.extend((0..thread.messages.len()).map(|index| (index, item.part_opener(MORE.at(index as u64)))));
            }
            CommentRow::card(thread, name)
                .state(cx.chosen.contains(&thread.id), !cx.read_only && !thread.locked, cx.now)
                .lead(is_lead)
                .actions(if cx.form == CommentsForm::Replies { CardActions::Inline } else { CardActions::Menu })
                .checkmark(cx.form == CommentsForm::Full)
                .focus_reply(is_lead && item.row.activated_by_key)
                .submit_key(cx.reply_submit)
                .drafts(editing, if is_lead { cx.reply } else { "" })
        }
    }
}

struct EventCx {
    clicks: u8,
    read_only: bool,
    form: CommentsForm,
    folds: bool,
}

fn apply_collection_events(
    events: Vec<CollectionEvent<CardKey, Vec<CardEvent>>>,
    source: &Rows<'_>,
    cx: EventCx,
    state: &mut CommentsPanelState,
    edits: &mut Vec<CommentEdit>,
) {
    let group_page = |at: usize| if cx.folds { source.projected.group_pages.get(at).copied().flatten() } else { None };
    for event in events {
        match event {
            CollectionEvent::Item(_, card_events) => {
                for event in card_events {
                    apply(event, state, edits);
                }
            }
            // A click or Enter on a heading folds or unfolds its page; Left and Right set it.
            CollectionEvent::Activate(CardKey::Group(at)) => {
                if let Some(page) = group_page(at) {
                    toggle(&mut state.collapsed_pages, page);
                }
            }
            // A double click on a card edits its comment in place.
            CollectionEvent::Activate(CardKey::Thread(id)) if cx.clicks == 2 && !cx.read_only && cx.form == CommentsForm::Full => {
                if let Some(thread) = source.thread(id).filter(|thread| !thread.locked) {
                    let text = thread.messages.first().map(|message| message.text.clone()).unwrap_or_default();
                    state.edit(id, 0, text);
                }
            }
            CollectionEvent::Open(change) => {
                if let CardKey::Group(at) = change.key
                    && let Some(page) = group_page(at)
                {
                    state.collapsed_pages.retain(|&folded| folded != page);
                    if !change.open {
                        state.collapsed_pages.push(page);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The heading a thread falls under for `sort`, with its page; `None` for none.
fn group_of(
    words: &CommentsWords,
    kinds: &AnnotateWords,
    page_label: &dyn Fn(usize) -> String,
    thread: &CommentThread,
    sort: CommentSort,
    form: CommentsForm,
) -> Option<Heading> {
    match sort {
        CommentSort::Page => thread.anchor.page().map(|page| {
            let word = if form == CommentsForm::Replies && matches!(thread.anchor, CommentAnchor::Slide { .. }) { &words.slide } else { &words.page };
            (word.fill(&[("label", &page_label(page))]), Some(page))
        }),
        CommentSort::Author => {
            Some((thread.messages.first().map_or_else(|| words.unknown_author.as_str().to_owned(), |first| first.author.clone()), None))
        }
        CommentSort::Type => Some((kind_name(words, kinds, thread.kind), None)),
        CommentSort::Color => Some((thread.color.map_or_else(|| words.no_color.as_str().to_owned(), |color| color_name(kinds, color)), None)),
        CommentSort::Date => None,
    }
}

impl<H: Value> CommentsPanel<'_, H> {
    /// Shows the panel and reports what the user did.
    pub fn show(self, ui: &mut Ui) -> CommentsPanelOutput<H> {
        let CommentsPanel {
            label,
            threads,
            state,
            read_only,
            now,
            revision,
            page_label,
            header,
            form,
            page_order,
            reply_submit,
            select_mode,
            host_rows,
        } = self;
        let env = Env::of(ui);
        let words = env.words::<CommentsWords>();
        let kinds = env.words::<AnnotateWords>();
        // A reveal is a request for one pass: this one unfolds the thread's page and scrolls its card in, so later
        // passes leave the list where the user puts it.
        let real_pass = !ui.is_sizing_pass() && !craft_ui::runtime::measure::active(ui.ctx());
        let revealing = if real_pass { state.revealing.take() } else { state.revealing };
        if let Some(page) = revealing.and_then(|id| threads.iter().find(|thread| thread.id == id)).and_then(|thread| thread.anchor.page()) {
            state.collapsed_pages.retain(|&folded| folded != page);
        }
        let mut edits = Vec::new();
        let mut host = None;
        let body = |ui: &mut Ui, body: &mut BodyCx<'_>| -> Response {
            match header {
                CommentsHeader::Own => {
                    let digits = |n: usize| env.format().integer(n as u64);
                    let replies: usize = threads.iter().map(CommentThread::replies).sum();
                    Text::new(words.title.fill(&[("n", &digits(threads.len()))])).role(TypeRole::Title).show(ui);
                    Text::new(words.replies.text(replies as u64, &digits(replies))).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
                    TextField::search(words.search.clone(), Bind::bound(&mut state.search)).placeholder(words.search.clone()).show(ui);
                    Row::new().show(ui, |ui, _| {
                        sort_menu(ui, &words, state);
                        filter_menu(ui, &words, &kinds, threads, state);
                        if state.sort == CommentSort::Page {
                            pages_menu(ui, &words, threads, state);
                        }
                    });
                }
                CommentsHeader::Hosted => {
                    if state.search_open {
                        TextField::search(words.search.clone(), Bind::bound(&mut state.search)).placeholder(words.search.clone()).show(ui);
                    }
                }
            }
            if !read_only && form == CommentsForm::Full {
                let field = TextField::new(words.add_comment.clone(), Bind::bound(&mut state.new_comment))
                    .placeholder(words.add_comment.clone())
                    .submits()
                    .show(ui);
                let text = state.new_comment.trim().to_owned();
                if field.submitted && !text.is_empty() {
                    edits.push(CommentEdit::Add { text });
                    state.new_comment.clear();
                }
            }
            if threads.is_empty() {
                if form == CommentsForm::Replies {
                    return Notice::new(craft_theme::variant::Tone::Neutral, words.empty.clone()).layout(NoticeLayout::Centred).show(ui).response;
                }
                // A comment icon over what is missing and what to do about it.
                return Notice::new(craft_theme::variant::Tone::Neutral, words.empty_hint.clone())
                    .title(words.empty.clone())
                    .icon(NoticeIcon::Custom(IconSpec::svg(IconId::new("note"))))
                    .layout(NoticeLayout::Centred)
                    .show(ui)
                    .response;
            }
            let query = state.search.trim();
            let by_page = state.sort == CommentSort::Page;
            // The replies form's page headings are titles alone, as production's were: they neither fold nor count.
            let folds = by_page && form == CommentsForm::Full;
            let grouped = state.sort != CommentSort::Date;
            let collapsed: &[usize] = if folds { &state.collapsed_pages } else { &[] };
            let inputs = ProjectionInputs {
                threads,
                sort: state.sort,
                page_order,
                form,
                filter: &state.filter,
                query,
                collapsed,
                page_label: page_label.as_deref(),
                words: &words,
                kinds: &kinds,
                env: &env,
            };
            let projected = cached_projection(body, &inputs, revision);
            if projected.entries.is_empty() {
                return Notice::new(craft_theme::variant::Tone::Neutral, words.no_match.clone()).layout(NoticeLayout::Centred).show(ui).response;
            }
            let source = Rows { threads, projected };
            let lead = state.selected.lead;
            let chosen = state.selected.items.clone();
            let mut selection = card_selection(&state.selected);
            let reply: &str = &state.reply;
            let editing = state
                .editing
                .as_ref()
                .filter(|_| form == CommentsForm::Full && !read_only)
                .map(|(thread, index, text)| (*thread, *index, text.as_str()));
            let row_cx = RowBuildCx { words: &words, lead, chosen: &chosen, editing, reply, read_only, now, form, folds, reply_submit };
            let mut openers = Vec::new();
            let list = CommentList::new(label.clone(), Some(Bind::bound(&mut selection)), grouped, select_mode);
            let list = match revealing {
                Some(thread) => list.revealing(CardKey::Thread(thread)),
                None => list,
            };
            let out = list.show_items(ui, &source, &mut |_, item| build_row(&row_cx, &source, item, &mut openers));
            let list = out.response.clone();
            let clicks = out.activation_clicks;
            let mut buttons: Vec<(usize, Response)> = Vec::new();
            // The collection may build the lead's card more than once in a pass: each message's menu opens once, from
            // the last build's "..." button, so no two menus share a base id.
            for (index, opener) in openers.into_iter().rev() {
                if !buttons.iter().any(|(seen, _)| *seen == index)
                    && let Some(button) = out.opener(opener)
                {
                    buttons.push((index, button.clone()));
                }
            }
            buttons.reverse();
            let picked = thread_selection(&selection);
            // A click on a heading picks the heading alone: the threads stay selected.
            let headings_only = picked.items.is_empty() && !selection.items.is_empty();
            if !headings_only && set_selection(state, picked) {
                edits.push(CommentEdit::Select(lead_first(&state.selected)));
            }
            apply_collection_events(out.events, &source, EventCx { clicks, read_only, form, folds }, state, &mut edits);
            // The "..." buttons are the card drawn as the lead this pass.
            if !buttons.is_empty()
                && let Some(thread) = lead.and_then(|selected| source.thread(selected))
            {
                let editable = !read_only;
                for (index, button) in &buttons {
                    let rows = host_rows.as_ref().map_or_else(Vec::new, |rows| rows(thread, *index));
                    if let Some(action) = card_menu(ui, &words, button, *index, thread, editable, &rows) {
                        apply_menu(action, thread, *index, &rows, state, &mut edits, &mut host);
                    }
                }
            }
            list
        };
        let shown = Stack::new().fill().show(ui, body);
        let response = shown.inner.unwrap_or(shown.output);
        CommentsPanelOutput { response, edits, host }
    }
}

/// Applies what a card reported.
pub(super) fn apply(event: CardEvent, state: &mut CommentsPanelState, edits: &mut Vec<CommentEdit>) {
    match event {
        CardEvent::Mark { thread, marked } => edits.push(CommentEdit::Mark { thread, marked }),
        CardEvent::Resolve { thread, resolved } => edits.push(CommentEdit::Resolve { thread, resolved }),
        // Index 0 deletes the whole thread.
        CardEvent::Delete { thread } => delete(state, edits, thread, 0),
        CardEvent::EditText(text) => {
            if let Some((_, _, draft)) = state.editing.as_mut() {
                *draft = text;
            }
        }
        CardEvent::EditPost => {
            if let Some((thread, index, text)) = state.editing.take() {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    state.editing = Some((thread, index, text));
                } else {
                    edits.push(CommentEdit::Edit { thread, index, text });
                }
            }
        }
        CardEvent::EditCancel => state.editing = None,
        // The draft belongs to the lead: typing in another card's reply box makes that card the lead.
        CardEvent::ReplyText { thread, text } => {
            if state.selected.lead != Some(thread) && set_selection(state, Selection::single(thread)) {
                edits.push(CommentEdit::Select(lead_first(&state.selected)));
            }
            state.reply = text;
        }
        CardEvent::ReplyPost { thread } => {
            let text = state.reply.trim().to_owned();
            if state.selected.lead == Some(thread) && !text.is_empty() {
                edits.push(CommentEdit::Reply { thread, text });
                state.reply.clear();
            }
        }
    }
}

/// Asks the app to delete message `index` of `thread` (0: the whole thread). An edit of that message, or of one after
/// it, ends: once the host drops the message its index would name another message (the next reply), whose text the
/// stale draft would cover and a Save would replace.
fn delete(state: &mut CommentsPanelState, edits: &mut Vec<CommentEdit>, thread: ThreadId, index: usize) {
    if state.editing.as_ref().is_some_and(|(editing, edited, _)| *editing == thread && *edited >= index) {
        state.editing = None;
    }
    edits.push(CommentEdit::Delete { thread, index });
}

/// Applies the row of a card's menu that ran; a host row goes to `host` with the value of `rows` at its index.
fn apply_menu<H: Value>(
    action: CardMenu,
    thread: &CommentThread,
    index: usize,
    rows: &[Entry<H>],
    state: &mut CommentsPanelState,
    edits: &mut Vec<CommentEdit>,
    host: &mut Option<(ThreadId, usize, H)>,
) {
    let id = thread.id;
    match action {
        CardMenu::Edit => {
            let text = thread.messages.get(index).map(|message| message.text.clone()).unwrap_or_default();
            state.edit(id, index, text);
        }
        CardMenu::Status(status) => edits.push(CommentEdit::SetStatus { thread: id, status }),
        CardMenu::Copy => edits.push(CommentEdit::CopyText { thread: id, index }),
        CardMenu::Delete => delete(state, edits, id, index),
        CardMenu::Host(at) => {
            if let Some(value) = rows.get(at).and_then(Entry::value) {
                *host = Some((id, index, value.clone()));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use craft_behavior::Selection;
    use craft_ui::contract::Role;
    use craft_ui::testing::{Fixture, Room, last_frame_derived_builds, trial};
    use egui::{Key, Modifiers};

    use super::menus::{unique_authors, unique_colors, unique_kinds};
    use super::{CommentsPanel, CommentsPanelState, CommentsWords};
    use crate::annotate::AnnotationKind;
    use crate::comments::{CommentAnchor, CommentMessage, CommentSort, CommentThread, ThreadId};
    use crate::ui::annotate::AnnotateWords;

    fn msg(author: &str, text: &str) -> CommentMessage {
        CommentMessage { author: author.into(), created: 100, modified: None, text: text.into(), reactions: Vec::new(), read: true, deletable: true }
    }

    fn sample_thread(id: u64, page: usize, author: &str, text: &str) -> CommentThread {
        CommentThread {
            id: ThreadId(id),
            anchor: CommentAnchor::Page { page, at: [0.0, id as f64] },
            kind: None,
            color: None,
            messages: vec![msg(author, text)],
            statuses: Vec::new(),
            reply_statuses: Vec::new(),
            marked: false,
            locked: false,
            resolved: false,
        }
    }

    fn derived_builds(fixture: &Fixture) -> u32 {
        last_frame_derived_builds(fixture.ctx()).iter().map(|(_, count)| *count).sum()
    }

    fn has_card(fixture: &Fixture, text: &str) -> bool {
        fixture
            .by_role(Role::TREE_ITEM)
            .into_iter()
            .any(|row| fixture.tree().name_of(row.node).is_some_and(|name| name.contains(text)))
    }

    /// With `.revision(r)`, idle, hover, selection and clock-advance frames reuse the cached projection in O(1)
    /// without invoking `page_label`, while revision, sort and collapse changes invalidate and rebuild once.
    #[trial]
    fn comments_panel_caches_projection_with_revision_and_invalidates_on_change() {
        let threads: Vec<CommentThread> =
            (1..=16).map(|id| sample_thread(id, ((id - 1) / 4 + 1) as usize, "Ana", &format!("Note {id}."))).collect();
        let state = Rc::new(RefCell::new(CommentsPanelState::default()));
        let revision = Rc::new(Cell::new(1_u64));
        let now = Rc::new(Cell::new(500_i64));
        let page_label_calls = Rc::new(Cell::new(0_usize));
        let (shown_state, shown_rev, shown_now, shown_calls) = (state.clone(), revision.clone(), now.clone(), page_label_calls.clone());

        let mut fixture = Fixture::new(move |ui| {
            let mut state = shown_state.borrow_mut();
            let calls = shown_calls.clone();
            let _ = CommentsPanel::new("Comments", &threads, &mut state)
                .revision(shown_rev.get())
                .now(shown_now.get())
                .page_label(move |page| {
                    calls.set(calls.get() + 1);
                    format!("P-{page}")
                })
                .show(ui);
        });
        fixture.in_room(Room::Panel).settle();
        assert!(page_label_calls.get() > 0, "the initial pass builds the projection");

        page_label_calls.set(0);
        fixture.idle(3);
        assert_eq!(page_label_calls.get(), 0, "idle frames hit the cached projection without calling page_label");
        assert_eq!(derived_builds(&fixture), 0, "idle frames rebuild no derived projection");

        state.borrow_mut().selected = Selection::single(ThreadId(2));
        now.set(900);
        fixture.frame(Vec::new());
        assert_eq!(page_label_calls.get(), 0, "selection and clock changes reuse the cached projection");
        assert_eq!(derived_builds(&fixture), 0);

        state.borrow_mut().collapsed_pages.push(1);
        fixture.frame(Vec::new());
        assert!(page_label_calls.get() > 0, "collapsing a page invalidates the cached projection");
        assert!(derived_builds(&fixture) > 0);
        fixture.settle();
        assert!(!has_card(&fixture, "Note 1."), "collapsed page hides its cards");

        page_label_calls.set(0);
        revision.set(2);
        fixture.frame(Vec::new());
        assert!(page_label_calls.get() > 0, "bumping revision invalidates the cached projection");
        assert!(derived_builds(&fixture) > 0);

        page_label_calls.set(0);
        fixture.idle(2);
        assert_eq!(page_label_calls.get(), 0, "subsequent idle frames hit the refreshed cache");
        assert_eq!(derived_builds(&fixture), 0);

        state.borrow_mut().sort = CommentSort::Author;
        fixture.frame(Vec::new());
        assert!(derived_builds(&fixture) > 0, "changing sort order invalidates the cached projection");
        fixture.idle(2);
        assert_eq!(derived_builds(&fixture), 0, "settled Author sort hits cache");
    }

    /// Without `.revision(...)`, the fallback fingerprint caches across idle frames and detects in-place mutations to
    /// thread metadata, reply text (while searching) and custom `page_label` outputs.
    #[trial]
    fn comments_panel_fingerprint_fallback_caches_and_detects_mutations() {
        let threads = Rc::new(RefCell::new(vec![
            sample_thread(1, 1, "Ana", "Alpha note."),
            sample_thread(2, 2, "Bo", "Beta note."),
        ]));
        let state = Rc::new(RefCell::new(CommentsPanelState::default()));
        let prefix = Rc::new(RefCell::new(String::from("P")));
        let (shown_threads, shown_state, shown_prefix) = (threads.clone(), state.clone(), prefix.clone());

        let mut fixture = Fixture::new(move |ui| {
            let threads = shown_threads.borrow();
            let mut state = shown_state.borrow_mut();
            let prefix = shown_prefix.clone();
            let _ = CommentsPanel::new("Comments", &threads, &mut state)
                .page_label(move |page| format!("{}-{page}", prefix.borrow()))
                .show(ui);
        });
        fixture.in_room(Room::Panel).settle();
        assert!(fixture.texts().iter().any(|run| run.text.contains("P-1")), "initial page label shows");

        fixture.idle(3);
        assert_eq!(derived_builds(&fixture), 0, "idle frames hit the fingerprint cache");

        *prefix.borrow_mut() = String::from("S");
        fixture.settle();
        assert!(fixture.texts().iter().any(|run| run.text.contains("S-1")), "custom page_label changes invalidate fallback cache");

        state.borrow_mut().filter.hidden_checks = vec![true];
        fixture.settle();
        assert!(has_card(&fixture, "Alpha note."), "unmarked card shows");

        threads.borrow_mut()[0].marked = true;
        fixture.settle();
        assert!(!has_card(&fixture, "Alpha note."), "in-place marked mutation invalidates fallback cache");

        state.borrow_mut().filter.clear();
        state.borrow_mut().search = "needle".into();
        fixture.settle();
        assert!(!has_card(&fixture, "Beta note."), "search hides non-matching cards");

        threads.borrow_mut()[1].messages.push(msg("Cy", "Found the needle here"));
        fixture.settle();
        assert!(has_card(&fixture, "Beta note."), "reply text mutation invalidates active search cache");
    }

    /// Filter facets deduplicate and sort accurately, and `filter_popup` only materializes submenu items when opened.
    #[trial]
    fn filter_popup_facets_deduplicate_and_run_lazily() {
        let mut t1 = sample_thread(1, 1, "Bo", "First.");
        t1.kind = Some(AnnotationKind::Highlight);
        t1.color = Some([255, 200, 0]);
        let mut t2 = sample_thread(2, 1, "Ana", "Second.");
        t2.kind = None;
        t2.color = None;
        let mut t3 = sample_thread(3, 2, "Bo", "Third.");
        t3.kind = Some(AnnotationKind::Highlight);
        t3.color = Some([255, 200, 0]);
        let mut t4 = sample_thread(4, 2, "", "Fourth.");
        t4.kind = Some(AnnotationKind::Note);
        t4.color = Some([0, 128, 255]);
        let threads = vec![t1, t2, t3, t4];

        let words = CommentsWords::default();
        let kinds = AnnotateWords::default();
        assert_eq!(unique_authors(&threads), vec!["", "Ana", "Bo"]);
        assert_eq!(unique_colors(&threads), vec![None, Some([0, 128, 255]), Some([255, 200, 0])]);
        let unique = unique_kinds(&words, &kinds, &threads);
        assert_eq!(unique.len(), 3, "duplicate Highlight kind is deduplicated: {unique:?}");
        assert!(unique.contains(&None));
        assert!(unique.contains(&Some(AnnotationKind::Highlight)));
        assert!(unique.contains(&Some(AnnotationKind::Note)));

        let state = Rc::new(RefCell::new(CommentsPanelState::default()));
        let shown_state = state.clone();
        let mut fixture = Fixture::new(move |ui| {
            let mut state = shown_state.borrow_mut();
            let _ = CommentsPanel::new("Comments", &threads, &mut state).show(ui);
        });
        fixture.in_room(Room::Panel).settle();
        assert!(fixture.by_label("Author").is_none(), "closed filter menu builds no submenu items");

        let funnel = fixture.by_label("Filter comments");
        assert!(funnel.is_some(), "filter button is shown");
        if let Some(funnel) = funnel {
            fixture.click(&funnel).settle();
        }
        let author_menu = fixture.by_label("Author");
        assert!(author_menu.is_some(), "opening filter menu shows Author submenu");
        if let Some(author_menu) = author_menu {
            fixture.click(&author_menu).settle();
        }
        let bo_row = fixture.by_label("Bo");
        assert!(bo_row.is_some(), "opening Author submenu builds deduplicated author rows");
        if let Some(bo_row) = bo_row {
            fixture.click(&bo_row).settle();
        }
        fixture.key(Key::Escape, Modifiers::NONE).settle();
        fixture.key(Key::Escape, Modifiers::NONE).settle();
        assert_eq!(state.borrow().filter.hidden_authors, vec!["Bo".to_owned()]);
        assert!(!has_card(&fixture, "First."), "Bo's comments are hidden after toggling filter");
        assert!(has_card(&fixture, "Second."), "Ana's comment remains shown");
    }
}
