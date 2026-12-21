//! The Comments panel (Acrobat's right-hand comment list; 11-visual-spec §3, audit `a15-*`).
//!
//! The list, its search, filters, sort, folding, inline editors and reply box are the framework's
//! [`CommentsPanel`]. This module maps the document's annotations to its threads and its edits
//! back to engine edits, and draws the header's filter and "…" buttons for the chrome.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use craft::behavior::IconId;
use craft::review::ui::comments::{CommentEdit, CommentsHeader, CommentsPanel, CommentsPanelOutput, CommentsPanelState, comments_more_menu};
use craft::review::{CommentAnchor, CommentThread, PageOrder, ReviewStatus, ReviewerStatus, ThreadId};
use craft::theme::{ControlSize, TypeRole, Variant};
use craft::ui::buttons::{Button, IconButton};
use craft::ui::contract::{Entry, Pad, Props as _, RowAlign, SelectMode, Show as _, ShowContainer as _, clicked};
use craft::ui::display::{Icon, Shade, Text};
use craft::ui::layout_components::{Row, Stack};
use craft::ui::primitives::{IconSpec, SubmitKey};
use craft::ui::runtime::env::Env;
use craft::ui::style::SurfaceKind;
use pdfcraft_engine::{Document, Edit, NoteIcon, ReviewState, Shape};
use pdfcraft_render::{Annotation, AttachmentSource, DocInfo, ReviewStates};

// PLAN: assumed `crate::comments::{kind_of, pdf_date_seconds, thread_id, rgb8}` re-exported (`rgb8` is private in w7's bridge) and `CommentView::{panel, select_keys, copy_text_request}` (pdf-comments-w7)
use crate::comments::{CommentPrefs, CommentTool, CommentView, kind_of, pdf_date_seconds, rgb8, thread_id};
use crate::panels::Nav;

/// Where a new note goes: this far from the page's right edge and down from its top, in page units.
const NOTE_FROM_RIGHT: f32 = 44.0;
const NOTE_FROM_TOP: f32 = 24.0;

/// Reader-friendly names for annotation subtypes (the PDF names are shown in tooltips).
pub fn subtype_label(s: &str) -> &str {
    match s {
        "Text" => "Note",
        "FreeText" => "Text box",
        "StrikeOut" => "Strikethrough",
        "Square" => "Rectangle",
        "Circle" => "Oval",
        "Ink" => "Drawing",
        "PolyLine" => "Polyline",
        "FileAttachment" => "Attachment",
        "Caret" => "Insert text",
        other => other,
    }
}

/// The comment type as the panel names it, telling callouts, clouds and replaced text apart by `/IT`.
pub fn kind_label(a: &Annotation) -> &str {
    match a.intent.as_deref() {
        // Replace Text: the caret (`/IT /Replace`) is the group's primary; earlier builds made
        // the strikeout primary.
        Some("StrikeOutTextEdit" | "Replace") => "Replace text",
        Some("FreeTextCallout") => "Callout",
        Some("PolygonCloud") => "Cloud",
        Some("FreeTextTypeWriter") => "Typewriter",
        Some("FreehandHighlight") if a.subtype == "Ink" => "Freehand-Highlight",
        _ => subtype_label(&a.subtype),
    }
}

/// The number shown in the header: comments, not their replies or status changes.
pub fn count(info: &DocInfo) -> usize {
    info.annotations.iter().filter(|a| a.is_comment()).count()
}

/// The replies under the header's count, at any depth: not status changes, checkmarks or group
/// subordinates (`/RT /Group`, such as Replace Text's strikeout: part of the comment, not a reply).
pub fn reply_count(info: &DocInfo) -> usize {
    info.annotations.iter().filter(|a| a.is_reply() && a.state.is_none() && !a.is_group_member()).count()
}

/// The items a card's menu adds after the framework's own rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardRow {
    SaveAttachment,
    OpenAttachment,
    ToggleCheck,
    CopyText,
    Properties,
    MakeDefault,
    CopyComment,
}

/// Which annotation each thread and message is, for turning the panel's edits back into the
/// engine's `(page, index)` keys.
#[derive(Debug)]
struct ThreadMap {
    /// Per thread, the annotation of each message: the comment first, then its replies.
    keys: HashMap<ThreadId, Vec<(usize, usize)>>,
    /// The thread every annotation of a thread belongs to, group members and replies included.
    owner: HashMap<(usize, usize), ThreadId>,
    /// Position of each `(page, index)` annotation in `DocInfo::annotations`, for O(1) lookup.
    annot_index: HashMap<(usize, usize), usize>,
}

impl ThreadMap {
    /// The annotation of message `index` of `thread`.
    fn key(&self, thread: ThreadId, index: usize) -> Option<(usize, usize)> {
        self.keys.get(&thread)?.get(index).copied()
    }

    /// The annotation at `(page, index)` in `info`.
    fn annotation<'a>(&self, info: &'a DocInfo, key: (usize, usize)) -> Option<&'a Annotation> {
        let &idx = self.annot_index.get(&key)?;
        info.annotations.get(idx)
    }
}

/// Monotonic global revision counter for [`CachedComments`] so `CommentsPanel::revision` never
/// collides across rebuilds or document tabs.
static NEXT_COMMENTS_CACHE_REV: AtomicU64 = AtomicU64::new(1);

/// Cached comment threads, annotation lookup map, and reply count for the Comments panel.
/// Rebuilt only when the document content generation, identity preferences, shared-review state,
/// or interface locale changes.
#[derive(Debug)]
pub(crate) struct CachedComments {
    doc_id: pdfcraft_engine::DocId,
    revision: u64,
    generation: u64,
    reload_generation: u64,
    shared_review: bool,
    author: String,
    email: String,
    locale: String,
    threads: Vec<CommentThread>,
    map: ThreadMap,
    thread_index: HashMap<ThreadId, usize>,
    reply_count: usize,
    /// Lead thread whose message `deletable` flags have been populated for `generation`.
    deletable_lead: Option<ThreadId>,
}

impl CachedComments {
    fn matches_inputs(&self, doc: &Document, prefs: &CommentPrefs, locale: &str) -> bool {
        self.doc_id == doc.id
            && self.generation == doc.content_generation()
            && self.reload_generation == doc.reload_generation()
            && self.shared_review == doc.shared_review().is_some()
            && self.author == prefs.author
            && self.email == prefs.email
            && self.locale == locale
    }

    fn build(doc: &Document, prefs: &CommentPrefs, locale: &str) -> Self {
        let (threads, map) = threads(doc, prefs);
        let thread_index = threads.iter().enumerate().map(|(i, thread)| (thread.id, i)).collect();
        let reply_count = reply_count(&doc.info);
        Self {
            doc_id: doc.id,
            revision: NEXT_COMMENTS_CACHE_REV.fetch_add(1, Ordering::Relaxed),
            generation: doc.content_generation(),
            reload_generation: doc.reload_generation(),
            shared_review: doc.shared_review().is_some(),
            author: prefs.author.clone(),
            email: prefs.email.clone(),
            locale: locale.to_owned(),
            threads,
            map,
            thread_index,
            reply_count,
            deletable_lead: None,
        }
    }

    fn thread(&self, id: ThreadId) -> Option<&CommentThread> {
        let &idx = self.thread_index.get(&id)?;
        self.threads.get(idx)
    }

    /// Populates `message.deletable` on the single `lead` thread in place, clearing the previous
    /// lead when selection moves. Only the lead card exposes message menus, so checking every
    /// thread would repeatedly scan the PDF's annotation list for every row.
    fn sync_deletable_for_lead(&mut self, doc: &Document, lead: Option<ThreadId>) {
        if self.deletable_lead == lead {
            return;
        }
        if let Some(prev) = self.deletable_lead
            && let Some(&idx) = self.thread_index.get(&prev)
            && let Some(thread) = self.threads.get_mut(idx)
        {
            for message in &mut thread.messages {
                message.deletable = false;
            }
        }
        if let Some(next) = lead
            && let Some(&idx) = self.thread_index.get(&next)
            && let Some(thread) = self.threads.get_mut(idx)
        {
            for (index, message) in thread.messages.iter_mut().enumerate() {
                message.deletable = self.map.key(next, index).is_some_and(|(page, at)| doc.annotation_deletable(page, at));
            }
        }
        self.deletable_lead = lead;
    }
}

fn ensure_cached_mut<'a>(cache: &'a mut Option<CachedComments>, doc: &Document, prefs: &CommentPrefs) -> &'a mut CachedComments {
    let locale = crate::i18n::current().code();
    if cache.as_ref().is_some_and(|cached| !cached.matches_inputs(doc, prefs, locale)) {
        *cache = None;
    }
    cache.get_or_insert_with(|| CachedComments::build(doc, prefs, locale))
}

/// Ensures `cache` matches `doc`, `prefs`, and the current locale, rebuilding only on change.
pub(crate) fn ensure_cached<'a>(cache: &'a mut Option<CachedComments>, doc: &Document, prefs: &CommentPrefs) -> &'a CachedComments {
    ensure_cached_mut(cache, doc, prefs)
}

fn review_status(state: &str) -> Option<ReviewStatus> {
    Some(match state {
        "None" => ReviewStatus::None,
        "Accepted" => ReviewStatus::Accepted,
        "Rejected" => ReviewStatus::Rejected,
        "Cancelled" => ReviewStatus::Cancelled,
        "Completed" => ReviewStatus::Completed,
        _ => return None,
    })
}

fn review_state(status: ReviewStatus) -> ReviewState {
    match status {
        ReviewStatus::None => ReviewState::None,
        ReviewStatus::Accepted => ReviewState::Accepted,
        ReviewStatus::Rejected => ReviewState::Rejected,
        ReviewStatus::Cancelled => ReviewState::Cancelled,
        ReviewStatus::Completed => ReviewState::Completed,
    }
}

/// Each reviewer's latest status on `a` with the text of the status reply that set it. A state
/// is "for the specified user" (ISO 32000-2 §12.5.6.3); an unknown state name is skipped.
fn reviewer_statuses(states: &ReviewStates<'_>, a: &Annotation) -> Vec<ReviewerStatus> {
    states
        .statuses(a)
        .into_iter()
        .filter_map(|(who, state)| {
            let status = review_status(state)?;
            let text = states
                .history(a)
                .iter()
                .rev()
                .find(|r| !r.is_mark() && r.state.is_some() && r.author.as_deref().unwrap_or_default().trim() == who.trim())
                .and_then(|r| r.contents.clone())
                .unwrap_or_default();
            Some(ReviewerStatus { reviewer: who.to_owned(), status, text })
        })
        .collect()
}

fn message(a: &Annotation, deletable: bool) -> craft::review::CommentMessage {
    craft::review::CommentMessage {
        author: a.author.clone().unwrap_or_default(),
        created: a.modified_pdf.as_deref().and_then(pdf_date_seconds).unwrap_or(0),
        modified: None,
        text: a.contents.clone().unwrap_or_default(),
        reactions: Vec::new(),
        read: true,
        deletable,
    }
}

/// The document's comments as the panel's threads, in document order, and the map back to the
/// annotations. Replies find their parent by reference (`/NM` need not be unique) and a reply at
/// any depth joins the thread of the comment it starts from. Status and checkmark replies are
/// read through `ReviewStates`, so they are no messages. A group (`/RT /Group`, ISO 32000-2
/// §12.5.6.2) is one comment, its primary's: a subordinate is no reply, and a reply to one is
/// the group's.
fn threads(doc: &pdfcraft_engine::Document, prefs: &CommentPrefs) -> (Vec<CommentThread>, ThreadMap) {
    let info = &doc.info;
    let author = prefs.author_for(Some(doc));
    let tops = pdfcraft_render::thread_tops(&info.annotations);
    let states = ReviewStates::new(&info.annotations);
    let mut replies: HashMap<(usize, usize), Vec<&Annotation>> = HashMap::new();
    for a in &info.annotations {
        if a.is_group_member() {
            continue;
        }
        if let Some(parent) = a.parent
            && a.state.is_none()
        {
            replies.entry(tops.get(&(a.page, a.index)).copied().unwrap_or(parent)).or_default().push(a);
        }
    }
    let mut list = Vec::new();
    let mut keys = HashMap::new();
    for a in info.annotations.iter().filter(|a| a.is_comment() && !a.is_group_member()) {
        let key = (a.page, a.index);
        let id = thread_id(key.0, key.1);
        let replies = replies.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let mut messages = vec![message(a, false)];
        let mut members = vec![key];
        for r in replies {
            messages.push(message(r, false));
            members.push((r.page, r.index));
        }
        list.push(CommentThread {
            id,
            anchor: CommentAnchor::Page { page: a.page, at: [f64::from(a.rect[0]), f64::from(a.rect[1])] },
            kind: Some(kind_of(&info.annotations, a)),
            color: a.color.map(rgb8),
            messages,
            statuses: reviewer_statuses(&states, a),
            reply_statuses: replies.iter().flat_map(|r| reviewer_statuses(&states, r)).collect(),
            marked: states.marked_by(a, &author),
            locked: a.locked,
            resolved: false,
        });
        keys.insert(id, members);
    }
    let mut annot_index = HashMap::with_capacity(info.annotations.len());
    for (i, a) in info.annotations.iter().enumerate() {
        annot_index.entry((a.page, a.index)).or_insert(i);
    }
    let owner = info
        .annotations
        .iter()
        .filter_map(|a| {
            let key = (a.page, a.index);
            let top = tops.get(&key).copied().unwrap_or(key);
            let id = thread_id(top.0, top.1);
            keys.contains_key(&id).then_some((key, id))
        })
        .collect();
    (list, ThreadMap { keys, owner, annot_index })
}

/// The rows a comment's card menu adds: its attachment, checkmark, copy and properties. Replies
/// add none.
fn card_rows(doc: &Document, map: &ThreadMap, thread: &CommentThread, index: usize) -> Vec<Entry<CardRow>> {
    let info = &doc.info;
    let Some(a) = (index == 0).then(|| map.key(thread.id, 0)).flatten().and_then(|key| map.annotation(info, key)) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let source = AttachmentSource::Annotation { page: a.page, index: a.index };
    if let Some(file) = info.attachments.iter().find(|f| f.source == source) {
        rows.push(Entry::new(CardRow::SaveAttachment, tl!("Save attachment…").to_string()));
        if file.name.to_lowercase().ends_with(".pdf") {
            rows.push(Entry::new(CardRow::OpenAttachment, tl!("Open in a new tab").to_string()));
        }
        rows.push(Entry::separator());
    }
    let check = if thread.marked { tl!("Remove checkmark") } else { tl!("Mark with checkmark") };
    rows.push(Entry::new(CardRow::ToggleCheck, check.to_string()));
    rows.push(Entry::new(CardRow::CopyText, tl!("Copy text").to_string()));
    rows.push(Entry::new(CardRow::Properties, tl!("Properties…").to_string()));
    let defaultable = crate::comments::defaultable(a);
    let mut make_default = Entry::new(CardRow::MakeDefault, tl!("Make Current Properties Default").to_string()).enabled(defaultable);
    if !defaultable {
        make_default = make_default.disabled_reason(tl!("Comments of this kind have no tool to set defaults for").to_string());
    }
    rows.push(make_default);
    rows.push(Entry::new(CardRow::CopyComment, tl!("Copy comment").to_string()));
    rows
}

fn now_seconds() -> i64 {
    crate::platform::wall_time().duration_since(UNIX_EPOCH).ok().and_then(|d| i64::try_from(d.as_secs()).ok()).unwrap_or(0)
}

/// Keeps the panel's selection and reveal state in step with the page's annotation selection.
fn sync_selection_and_reveal(comments: &mut CommentView, map: &ThreadMap, take_reveal: bool) {
    // Keep the panel's selection in step with the page's (clicks on the page, or newly added comments),
    // without disturbing an open inline editor.
    let mut selected_threads = Vec::new();
    for key in comments.selection() {
        if let Some(&id) = map.owner.get(&key)
            && !selected_threads.contains(&id)
        {
            selected_threads.push(id);
        }
    }
    let lead = selected_threads.first().copied();
    let synced = craft::behavior::Selection::new(selected_threads, lead, lead);
    let multi = synced.items.len() > 1;
    if comments.panel.selected.items != synced.items || comments.panel.selected.lead != synced.lead {
        comments.panel.selected = synced.clone();
    }
    // A comment selected elsewhere (on the page, or just added) is revealed in this same pass: the
    // panel unfolds its page and scrolls its card in. A reply or group member reveals its comment.
    // `reveal` drops an inline edit when the lead changes, so preserve a newly opened editor on the
    // revealed comment or an unsaved note being typed in another card.
    if take_reveal
        && std::mem::take(&mut comments.reveal)
        && let Some(id) = comments.selection().first().and_then(|key| map.owner.get(key).copied())
    {
        let saved_edit = comments.panel.editing.clone();
        comments.panel.reveal(id);
        if multi {
            comments.panel.selected = synced;
        }
        match saved_edit {
            Some((thread, index, text)) if thread == id => comments.panel.edit(thread, index, text),
            Some((thread, index, text)) if !text.is_empty() => {
                comments.panel.editing = Some((thread, index, text));
            }
            _ => {}
        }
    }
}

struct EditCx<'a> {
    doc: &'a Document,
    cached: &'a CachedComments,
    prefs: &'a CommentPrefs,
    current_page: usize,
}

fn apply_host_row(cx: &EditCx<'_>, comments: &mut CommentView, host: (ThreadId, usize, CardRow), author: &str, applied: &mut Vec<Edit>) {
    let (id, index, row) = host;
    let Some(key) = cx.cached.map.key(id, index) else { return };
    match row {
        CardRow::SaveAttachment => comments.attachment_request = Some((key.0, key.1, false)),
        CardRow::OpenAttachment => comments.attachment_request = Some((key.0, key.1, true)),
        CardRow::ToggleCheck => {
            let marked = cx.cached.thread(id).is_some_and(|t| t.marked);
            applied.push(Edit::MarkAnnotation { page: key.0, index: key.1, marked: !marked, author: author.to_owned() });
        }
        CardRow::CopyText => {
            let text = cx.cached.map.annotation(&cx.doc.info, key).and_then(|a| a.contents.clone()).unwrap_or_default();
            comments.copy_text_request = Some(text);
        }
        CardRow::Properties => comments.props_request = Some(key),
        CardRow::MakeDefault => comments.default_request = Some(key),
        CardRow::CopyComment => {
            // The card's comment alone (the page's menu copies the whole selection).
            comments.select_only(key);
            comments.copy_request = true;
        }
    }
}

fn apply_panel_output(
    cx: &EditCx<'_>,
    comments: &mut CommentView,
    output: CommentsPanelOutput<CardRow>,
    edited_before: Option<(ThreadId, usize, String)>,
    nav: &mut Option<Nav>,
) -> Option<Edit> {
    if output.edits.is_empty() && output.host.is_none() {
        return None;
    }
    let info = &cx.doc.info;
    let map = &cx.cached.map;
    let mut applied = Vec::new();
    let author = cx.prefs.author_for(Some(cx.doc));
    for e in output.edits {
        match e {
            CommentEdit::Add { text, .. } => {
                let page = cx.current_page.min(info.pages.len().saturating_sub(1));
                if let Some(p) = info.pages.get(page) {
                    let at = p.view_to_user(p.width - NOTE_FROM_RIGHT, NOTE_FROM_TOP);
                    applied.push(Edit::AddAnnotation(pdfcraft_engine::NewAnnotation {
                        page,
                        shape: Shape::Note { at: [at[0] as f64, at[1] as f64], icon: NoteIcon::Comment },
                        style: cx.prefs.style(CommentTool::Note),
                        contents: text.trim().to_string(),
                        author: author.clone(),
                    }));
                }
            }
            CommentEdit::Reply { thread, text, .. } => {
                if let Some((page, index)) = map.key(thread, 0) {
                    applied.push(Edit::ReplyToAnnotation { page, index, text: text.trim().to_string(), author: author.clone() });
                }
            }
            CommentEdit::Edit { thread, index, text, .. } => {
                if let Some((page, index)) = map.key(thread, index) {
                    applied.push(Edit::SetAnnotationContents { page, index, text });
                }
            }
            CommentEdit::Delete { thread, index, .. } => {
                if let Some((page, at)) = map.key(thread, index)
                    && cx.doc.annotation_deletable(page, at)
                {
                    if index == 0 {
                        comments.clear_selection();
                    } else if let Some((et, ei, text)) = edited_before.clone()
                        && et == thread
                    {
                        // The reply the editor was on moved up one place; an edit of the deleted reply ends.
                        comments.panel.editing = (ei > index).then(|| (et, ei - 1, text));
                    }
                    applied.push(Edit::DeleteAnnotation { page, index: at });
                }
            }
            CommentEdit::SetStatus { thread, status, .. } => {
                if let Some((page, index)) = map.key(thread, 0) {
                    applied.push(Edit::SetAnnotationStatus { page, index, state: review_state(status), author: author.clone() });
                }
            }
            CommentEdit::Mark { thread, marked, .. } => {
                if let Some((page, index)) = map.key(thread, 0) {
                    applied.push(Edit::MarkAnnotation { page, index, marked, author: author.clone() });
                }
            }
            CommentEdit::Select(ids) => {
                // The lead goes first: `select_keys` makes its first key the one with the handles.
                let lead = comments.panel.selected.lead;
                let ordered = lead.into_iter().chain(ids.iter().copied().filter(|id| Some(*id) != lead));
                let keys: Vec<(usize, usize)> = ordered.filter_map(|id| map.key(id, 0)).collect();
                comments.select_keys(&keys);
                if let Some(&key) = keys.first()
                    && let Some(a) = map.annotation(info, key)
                {
                    let rotation = info.pages.get(a.page).map_or(0, |p| p.rotation);
                    *nav = Some(Nav::Flash(a.page, a.shown_rect(rotation)));
                }
            }
            CommentEdit::CopyText { thread, index, .. } => {
                if let Some(a) = map.key(thread, index).and_then(|key| map.annotation(info, key)) {
                    comments.copy_text_request = Some(a.contents.clone().unwrap_or_default());
                }
            }
            _ => {}
        }
    }
    if let Some(host) = output.host {
        apply_host_row(cx, comments, host, &author, &mut applied);
    }
    match applied.len() {
        0 | 1 => applied.pop(),
        _ => Some(Edit::Batch { label: tl!("Comments").to_string(), edits: applied }),
    }
}

/// Draw the panel. Returns an edit to apply (posting, replying, deleting…).
pub(crate) fn show(
    ui: &mut egui::Ui,
    doc: &Document,
    comments: &mut CommentView,
    current_page: usize,
    cache: &mut Option<CachedComments>,
    prefs: &CommentPrefs,
    nav: &mut Option<Nav>,
) -> Option<Edit> {
    let info = &doc.info;
    let allowed = doc.allows_annotation();
    let cached = ensure_cached_mut(cache, doc, prefs);
    let real_pass = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
    sync_selection_and_reveal(comments, &cached.map, real_pass);
    cached.sync_deletable_for_lead(doc, comments.panel.selected.lead);
    let cached: &CachedComments = cached;
    // The dock title has one line. Lay out its subtitle before the composer so both get their own space.
    let replies = cached.reply_count;
    if replies > 0 {
        let caption = crate::i18n::trn(crate::i18n::current(), replies as u64, "{n} reply", "{n} replies");
        Text::new(caption).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
    }
    // The panel ends an edit at or after a deleted reply. Below, the editor of a later reply follows that reply up.
    let edited_before = comments.panel.editing.clone();
    let output = CommentsPanel::new(tl!("Comments"), &cached.threads, &mut comments.panel)
        .header(CommentsHeader::Hosted)
        .page_order(PageOrder::Document)
        .select_mode(SelectMode::Multi)
        .reply_submit(SubmitKey::Enter)
        .read_only(!allowed)
        .now(now_seconds())
        .revision(cached.revision)
        .page_label(|page| info.pages.get(page).map_or("?", |p| p.label.as_str()).to_owned())
        .card_rows(|thread, index| card_rows(doc, &cached.map, thread, index))
        .show(ui);
    // Picking a card in the panel (even one already selected on the page) acts on the card's
    // comment, forgetting any group subordinate a page click remembered (#4358).
    if output.response.contains_pointer() && ui.input(|i| i.pointer.any_pressed()) {
        comments.member = None;
    }
    let cx = EditCx { doc, cached, prefs, current_page };
    apply_panel_output(&cx, comments, output, edited_before, nav)
}

/// Action triggered from the compact Shared Review card shown at the top of the Comments panel.
pub(crate) enum SharedReviewAction {
    #[cfg(not(target_arch = "wasm32"))]
    Check,
    #[cfg(not(target_arch = "wasm32"))]
    Publish {
        force_delete: bool,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ChooseFolder,
    SetEmail,
}

/// Compact Shared Review sync card displayed at the top of the Comments panel instead of over the
/// PDF canvas, keeping the reading area unobstructed.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn shared_review_card(view: &mut crate::DocView, doc: &Document, prefs: &CommentPrefs, ui: &mut egui::Ui) -> Option<SharedReviewAction> {
    let meta = doc.shared_review()?;
    if view.shared_review.bar_dismissed {
        return None;
    }
    let has_email = prefs.review_identity().is_some();
    let pending = prefs.review_identity().map(|id| doc.shared_review_pending(&id)).unwrap_or_default();
    let needs_folder = crate::shared_review::effective_folder(meta, &view.shared_review).is_none();
    let text = shared_review_card_text(&view.shared_review, doc.shared_review_sync(), pending, has_email, needs_folder);
    let mut action = None;
    let mut dismissed = false;
    let blocked = view.shared_review.blocked_deletes > 0;
    let has_error = view.shared_review.last_error.is_some();

    Stack::new().label(tl!("Shared review")).fill_width().surface(SurfaceKind::Raised).pad(Pad::Control).show(ui, |ui, _| {
        Row::new().fill_width().align(RowAlign::SpaceBetween).show(ui, |ui, _| {
            Row::new().show(ui, |ui, _| {
                Icon::new(IconSpec::svg(IconId::new("messages-square"))).show(ui);
                Text::new(tl!("Shared review").to_string()).role(TypeRole::Label).show(ui);
            });
            if clicked(&IconButton::new(IconId::new("close")).size(ControlSize::Sm).label(tl!("Dismiss")).show(ui)) {
                dismissed = true;
            }
        });
        Text::new(text.clone()).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
        Row::new().wrap(true).show(ui, |ui, _| {
            if (needs_folder || has_error)
                && clicked(&Button::new(tl!("Choose folder…").to_string()).size(ControlSize::Sm).variant(Variant::SECONDARY).show(ui))
            {
                action = Some(SharedReviewAction::ChooseFolder);
            }
            if !has_email && clicked(&Button::new(tl!("Set email…").to_string()).size(ControlSize::Sm).variant(Variant::SECONDARY).show(ui)) {
                action = Some(SharedReviewAction::SetEmail);
            }
            if blocked && clicked(&Button::new(tl!("Publish anyway").to_string()).size(ControlSize::Sm).variant(Variant::PRIMARY).show(ui)) {
                action = Some(SharedReviewAction::Publish { force_delete: true });
            }
            let publish_primary = pending.total() > 0 && !blocked && has_email;
            let check_variant = if publish_primary { Variant::SECONDARY } else { Variant::PRIMARY };
            if clicked(&Button::new(tl!("Check for new comments").to_string()).size(ControlSize::Sm).variant(check_variant).show(ui)) {
                action = Some(SharedReviewAction::Check);
            }
            let publish_variant = if publish_primary { Variant::PRIMARY } else { Variant::SECONDARY };
            if clicked(&Button::new(tl!("Publish comments").to_string()).size(ControlSize::Sm).variant(publish_variant).show(ui)) {
                action = Some(SharedReviewAction::Publish { force_delete: false });
            }
        });
    });
    ui.add_space(4.0);
    if dismissed {
        view.shared_review.bar_dismissed = true;
    }
    action
}

#[cfg(not(target_arch = "wasm32"))]
fn shared_review_card_text(
    state: &crate::SharedReviewViewState,
    tracker: &pdfcraft_engine::shared_review::SyncTracker,
    pending: pdfcraft_engine::shared_review::PendingChanges,
    has_email: bool,
    needs_folder: bool,
) -> String {
    let lang = crate::i18n::current();
    match state.busy {
        Some(crate::ReviewBusy::Checking) => return tl!("Checking for new comments…").to_string(),
        Some(crate::ReviewBusy::Publishing) => return tl!("Publishing comments…").to_string(),
        None => {}
    }
    if state.blocked_deletes > 0 {
        return crate::i18n::trn(
            lang,
            state.blocked_deletes as u64,
            "{n} deleted comment has replies from other reviewers and was kept on the server.",
            "{n} deleted comments have replies from other reviewers and were kept on the server.",
        );
    }
    if let Some(error) = state.last_error.as_deref() {
        return error.to_owned();
    }
    if needs_folder {
        return tl!("Choose the shared review folder to check for and publish comments.").to_string();
    }
    if !has_email {
        return match state.last_status.as_deref() {
            Some(status) => crate::i18n::fmt(tl!("{status} Set your email to publish comments."), &[("status", status)]),
            None => tl!("Set your email to publish your comments.").to_string(),
        };
    }
    if pending.total() > 0 {
        let count = crate::i18n::trn(lang, pending.total() as u64, "{n} unpublished change", "{n} unpublished changes");
        return match state.last_status.as_deref() {
            Some(status) => crate::i18n::fmt(tl!("{count} ({status})."), &[("count", &count), ("status", status)]),
            None => crate::i18n::fmt(tl!("{count} ready to publish."), &[("count", &count)]),
        };
    }
    if let Some(status) = state.last_status.as_deref() {
        return status.to_owned();
    }
    if tracker.synced_once { tl!("Comments are up to date.").to_string() } else { tl!("Check for new comments or publish yours.").to_string() }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn shared_review_card(view: &mut crate::DocView, doc: &Document, prefs: &CommentPrefs, ui: &mut egui::Ui) -> Option<SharedReviewAction> {
    doc.shared_review()?;
    if view.shared_review.bar_dismissed {
        return None;
    }
    let has_email = prefs.review_identity().is_some();
    let mut action = None;
    let mut dismissed = false;
    Stack::new().label(tl!("Shared review")).fill_width().surface(SurfaceKind::Raised).pad(Pad::Control).show(ui, |ui, _| {
        Row::new().fill_width().align(RowAlign::SpaceBetween).show(ui, |ui, _| {
            Row::new().show(ui, |ui, _| {
                Icon::new(IconSpec::svg(IconId::new("messages-square"))).show(ui);
                Text::new(tl!("Shared review").to_string()).role(TypeRole::Label).show(ui);
            });
            if clicked(&IconButton::new(IconId::new("close")).size(ControlSize::Sm).label(tl!("Dismiss")).show(ui)) {
                dismissed = true;
            }
        });
        Text::new(tl!("Syncing with a shared review folder is available in the desktop app.").to_string())
            .role(TypeRole::Caption)
            .shade(Shade::Muted)
            .show(ui);
        if !has_email && clicked(&Button::new(tl!("Set email…").to_string()).size(ControlSize::Sm).variant(Variant::SECONDARY).show(ui)) {
            action = Some(SharedReviewAction::SetEmail);
        }
    });
    ui.add_space(4.0);
    if dismissed {
        view.shared_review.bar_dismissed = true;
    }
    action
}

/// The Comments panel header's search toggle and its filter popover and options menus. Returns the
/// command of the action picked (from the filter popover or "…" menu), for the caller to run.
pub(crate) fn header(
    ui: &mut egui::Ui,
    doc: &Document,
    state: &mut CommentsPanelState,
    cache: &mut Option<CachedComments>,
    prefs: &CommentPrefs,
    enabled: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    let cached = ensure_cached(cache, doc, prefs);
    let list = &cached.threads;
    let env = Env::of(ui);
    let has_review = doc.shared_review().is_some();
    // Close Comments lives in the dock header's end slot separated by a divider, so these buttons
    // fill only the host action cluster using compact icon spacing.
    let btn_count = if has_review { 5.0 } else { 3.0 };
    let icon_gap = env.tokens.space.gap.tight;
    let action_width = btn_count * env.tokens.size.control.sm + (btn_count - 1.0) * icon_gap;
    let room = ui.available_width();
    if room.is_finite() && !ui.is_sizing_pass() && room > action_width {
        ui.add_space(room - action_width);
    }
    let prev_gap = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = icon_gap;
    let mut review_cmd: Option<&'static str> = None;
    if has_review {
        let sync = IconButton::new(IconSpec::svg(IconId::new("rotate_cw")))
            .size(ControlSize::Sm)
            .label(tl!("Sync comments").to_string())
            .enabled(enabled("comment.review_check"))
            .show(ui);
        if clicked(&sync) {
            review_cmd = Some("comment.review_check");
        }
        #[cfg(not(target_arch = "wasm32"))]
        let has_pending = prefs.review_identity().is_some_and(|id| doc.shared_review_pending(&id).total() > 0);
        #[cfg(target_arch = "wasm32")]
        let has_pending = false;
        let publish = IconButton::new(IconSpec::svg(IconId::new("cloud-upload")))
            .size(ControlSize::Sm)
            .label(tl!("Publish").to_string())
            .selected(has_pending)
            .enabled(enabled("comment.review_publish"))
            .show(ui);
        if has_pending {
            super::comments_filter::paint_active_dot(ui, &publish);
        }
        if clicked(&publish) {
            review_cmd = Some("comment.review_publish");
        }
    }
    let search = IconButton::new(IconSpec::svg(IconId::new("search")))
        .label(tl!("Search comments").to_string())
        .size(ControlSize::Sm)
        .selected(state.search_open)
        .show(ui);
    if craft::ui::contract::clicked(&search) {
        state.search_open = !state.search_open;
        if !state.search_open {
            state.search.clear();
        }
    }
    let filter_active = state.filter.is_active() || doc.comments_hidden();
    let filter = IconButton::new(IconSpec::svg(IconId::new("funnel")))
        .size(ControlSize::Sm)
        .label(tl!("Filter comments").to_string())
        .selected(filter_active)
        .show(ui);
    if filter_active {
        super::comments_filter::paint_active_dot(ui, &filter);
    }
    let filter_cmd = super::comments_filter::show(ui, &filter, list, state, doc.comments_hidden(), enabled("comment.hide_all"));
    let more = IconButton::new(IconSpec::svg(IconId::new("more"))).size(ControlSize::Sm).label(tl!("More options").to_string()).show(ui);
    ui.spacing_mut().item_spacing.x = prev_gap;
    let hide_all = if doc.comments_hidden() { tl!("Show all comments") } else { tl!("Hide all comments") };
    let mut rows = vec![
        Entry::new("comment.hide_all", hide_all.to_string()).enabled(enabled("comment.hide_all")),
        Entry::new("comment.summarize", tl!("Create PDF comment summary…").to_string()).enabled(enabled("comment.summarize")),
        Entry::new("comment.export", tl!("Export all to data file…").to_string()).enabled(enabled("comment.export")),
        Entry::new("comment.import", tl!("Import comments…").to_string()).enabled(enabled("comment.import")),
    ];
    if doc.shared_review().is_some() {
        rows.push(Entry::separator());
        rows.push(Entry::new("comment.review_check", tl!("Check for new comments").to_string()).enabled(enabled("comment.review_check")));
        rows.push(Entry::new("comment.review_publish", tl!("Publish comments").to_string()).enabled(enabled("comment.review_publish")));
    }
    // Into the pages, for good once saved: apart from the list's other commands.
    rows.push(Entry::separator());
    rows.push(Entry::new("comment.flatten", tl!("Flatten comments").to_string()).enabled(enabled("comment.flatten")));
    let more_cmd = comments_more_menu(ui, &more, list, state, &rows);
    review_cmd.or(filter_cmd).or(more_cmd)
}

#[cfg(test)]
mod tests {
    use pdfcraft_render::Annotation;

    use super::*;

    /// Builds a minimal annotation for comments-panel tests.
    fn mock_annotation(subtype: &str, intent: Option<&str>) -> Annotation {
        Annotation {
            page: 0,
            subtype: subtype.into(),
            author: None,
            contents: None,
            modified: None,
            modified_pdf: None,
            name: None,
            in_reply_to: None,
            parent: None,
            grouped: false,
            rect: [0.0; 4],
            color: None,
            index: 0,
            state: None,
            quads: Vec::new(),
            locked: false,
            intent: intent.map(str::to_owned),
            fill_sign: false,
            no_rotate: false,
            points: Vec::new(),
            text_box: None,
            popup: None,
        }
    }

    /// Checks that a freehand highlight annotation uses its localized kind label.
    #[test]
    fn comment_messages_keep_the_seconds_from_the_pdf_date() {
        let mut annotation = mock_annotation("Text", None);
        annotation.modified = Some("2026-12-01 08:02".into());
        annotation.modified_pdf = Some("D:20261201080217+08'00'".into());
        let first = message(&annotation, false).created;
        assert_eq!(first, chrono::DateTime::parse_from_rfc3339("2026-12-01T08:02:17+08:00").unwrap().timestamp());
        annotation.modified_pdf = Some("D:20261201080218+08'00'".into());
        assert_eq!(message(&annotation, false).created, first + 1);
    }

    #[test]
    fn freehand_highlight_kind_label() {
        let freehand = mock_annotation("Ink", Some("FreehandHighlight"));
        assert_eq!(kind_label(&freehand), "Freehand-Highlight");

        let plain_ink = mock_annotation("Ink", None);
        assert_eq!(kind_label(&plain_ink), "Drawing");

        let non_ink = mock_annotation("Square", Some("FreehandHighlight"));
        assert_eq!(kind_label(&non_ink), "Rectangle");
    }

    #[test]
    fn cached_comments_reuses_threads_and_patches_lead_deletable_in_place() {
        let mut session = pdfcraft_engine::Session::new();
        let blank = session.create_blank(200.0, 300.0, 1).unwrap();
        let id = session.open_new("review.pdf", blank).unwrap();
        let mut prefs = CommentPrefs::default();
        prefs.author = "Alice".into();
        session
            .apply(
                id,
                Edit::AddAnnotation(pdfcraft_engine::NewAnnotation {
                    page: 0,
                    shape: Shape::Note { at: [40.0, 40.0], icon: NoteIcon::Comment },
                    style: prefs.style(CommentTool::Note),
                    contents: "Check timing".into(),
                    author: "Alice".into(),
                }),
            )
            .unwrap();
        session.apply(id, Edit::ReplyToAnnotation { page: 0, index: 0, text: "Confirmed".into(), author: "Bob".into() }).unwrap();

        let mut cache = None;
        let doc = session.get(id).unwrap();
        let (tid, initial_rev) = {
            let cached = ensure_cached_mut(&mut cache, doc, &prefs);
            assert_eq!(cached.threads.len(), 1);
            assert_eq!(cached.reply_count, 1);
            assert!(!cached.threads[0].messages[0].deletable);
            let tid = cached.threads[0].id;
            let rev = cached.revision;
            cached.sync_deletable_for_lead(doc, Some(tid));
            assert!(cached.threads[0].messages[0].deletable);
            assert_eq!(cached.deletable_lead, Some(tid));
            (tid, rev)
        };

        // Re-reading with unchanged inputs reuses the cached entry and preserves lead state and revision.
        let again = ensure_cached(&mut cache, doc, &prefs);
        assert_eq!(again.deletable_lead, Some(tid));
        assert_eq!(again.revision, initial_rev);
        assert!(again.threads[0].messages[0].deletable);

        // Moving selection off the lead clears its deletable flag in place without bumping revision.
        let cached = ensure_cached_mut(&mut cache, doc, &prefs);
        cached.sync_deletable_for_lead(doc, None);
        assert!(!cached.threads[0].messages[0].deletable);
        assert_eq!(cached.deletable_lead, None);
        assert_eq!(cached.revision, initial_rev);

        // Changing identity prefs invalidates and rebuilds the cache with a fresh revision.
        prefs.author = "Carol".into();
        let rebuilt = ensure_cached(&mut cache, doc, &prefs);
        assert_eq!(rebuilt.author, "Carol");
        let rebuilt_rev = rebuilt.revision;
        assert_ne!(rebuilt_rev, initial_rev);

        // Adding another comment bumps content_generation and rebuilds threads with a fresh revision.
        session
            .apply(
                id,
                Edit::AddAnnotation(pdfcraft_engine::NewAnnotation {
                    page: 0,
                    shape: Shape::Note { at: [80.0, 80.0], icon: NoteIcon::Comment },
                    style: prefs.style(CommentTool::Note),
                    contents: "Second note".into(),
                    author: "Carol".into(),
                }),
            )
            .unwrap();
        let updated = ensure_cached(&mut cache, session.get(id).unwrap(), &prefs);
        assert_eq!(updated.threads.len(), 2);
        assert_eq!(updated.reply_count, 1);
        assert_ne!(updated.revision, rebuilt_rev);
    }
}
