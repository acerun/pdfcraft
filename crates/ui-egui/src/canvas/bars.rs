use craft::behavior::IconId;
use craft::pages::ui::PageBody;
use craft::theme::variant::Tone;
use craft::ui::contract::Show as _;
use craft::ui::notices::{Notice as Bar, NoticeAction, NoticeIcon, NoticeLayout};

use super::{DocView, Pos2, Rect, SnapshotKind};

/// Whether `p` lies in the bottom-left quadrant of `area`, where the page size shows (#1855).
pub(super) fn in_size_hint_zone(area: Rect, p: Pos2) -> bool {
    p.x >= area.min.x && p.x < area.center().x && p.y > area.center().y && p.y <= area.max.y
}

/// The current page's size, floating at the bottom-left of the document area while the pointer is
/// in that quadrant, as Acrobat does. Same formatter and unit as Document Properties. The pointer
/// counts only when it is over the body in the body's own layer, so a dialog or popup above hides the hint.
pub(super) fn page_size_hint(ui: &mut egui::Ui, body: &PageBody<'_>, page: &pdfcraft_render::PageInfo, units: crate::units::Unit) {
    let Some(pointer) = ui.input(|i| i.pointer.hover_pos()) else { return };
    let layer = ui.layer_id();
    let ctx = ui.ctx();
    let local = ctx.layer_transform_from_global(layer).map_or(pointer, |transform| transform * pointer);
    // Check the canvas layer without letting the badge's own text take away its hover.
    if ctx.layer_id_at(pointer) != Some(layer) || !ui.clip_rect().contains(local) || !in_size_hint_zone(body.rect, local) {
        return;
    }
    let text = units.size(f64::from(page.width), f64::from(page.height));
    // The card measures its own text and surface padding in the active theme. Give it the
    // available document width instead of guessing that width with egui's unrelated Body font.
    let left = (body.rect.min.x + 10.0).min(body.rect.max.x);
    let right = (body.rect.max.x - 10.0).max(left);
    let corner = egui::Rect::from_min_max(egui::pos2(left, body.rect.min.y), egui::pos2(right, (body.rect.max.y - 10.0).max(body.rect.min.y)));
    // The corner is in this layer's space; an Area is placed in screen space, so carry the
    // layer transform over (identity unless a caller set one on the page layer).
    let corner =
        ctx.layer_transform_to_global(layer).map_or(corner, |transform| egui::Rect::from_min_max(transform * corner.min, transform * corner.max));
    // Painted only for the pointer: egui skips non-interactable areas in its hit test, so the
    // page under the badge still takes presses and the badge's text takes no focus from them
    // (#9968). Keyboard Tab focus is unchanged (it never went through the hit test). Middle order
    // keeps it above the page and below tooltips; no fade, so entering the zone looks as before.
    egui::Area::new(egui::Id::unique(("page-size-hint", ui.scope_id())))
        .order(egui::Order::Middle)
        .fixed_pos(corner.min)
        .interactable(false)
        .fade_in(false)
        .show(ctx, |ui| {
            ui.set_max_size(corner.size());
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                Bar::new(Tone::Neutral, text).layout(NoticeLayout::Card).icon(NoticeIcon::None).show(ui);
            });
        });
}

/// What the notice bar's buttons ask for.
pub(super) enum Notice {
    /// Reload the file that changed on disk, dropping unsaved changes.
    Reload,
    Security,
    Signatures,
    Repairs,
    /// Highlight fields was turned on or off.
    FieldHighlights(bool),
    /// Open the JavaScript console (the form's scripts were turned off; the error is there).
    Console,
    /// Unlock… (enter the permissions password).
    Unlock,
    /// Close this historical snapshot tab (View signed version / View revision).
    Close,
    /// Stop showing the secured-document notice, in every document (#4035).
    HideSecured,
    /// Dismiss only the ordinary AcroForm reminder across sessions.
    DismissFormReminder,
    /// Lock the placed signatures into the page (#2149).
    LockSignatures,
    /// Check the shared review folder for new comments.
    #[cfg(not(target_arch = "wasm32"))]
    ReviewCheck,
    /// Publish local comments to the shared review folder.
    #[cfg(not(target_arch = "wasm32"))]
    ReviewPublish {
        force_delete: bool,
    },
    /// Choose a local or mounted shared review folder.
    #[cfg(not(target_arch = "wasm32"))]
    ReviewChooseFolder,
    /// Open Preferences ▸ Comment to configure the email for shared reviews.
    ReviewSetEmail,
}

/// One page notice bar with the icon `icon`.
fn bar(_tone: Tone, icon: IconId, text: String) -> Bar<'static> {
    // Production paints every notice bar on the soft accent surface, whatever it warns of; the icon says which kind.
    Bar::new(Tone::Info, text).layout(NoticeLayout::Bar).icon(NoticeIcon::Custom(icon.into()))
}

/// What decides which notices [`notices`] shows, besides the document itself.
#[derive(Clone, Copy)]
pub(super) struct NoticeFlags {
    /// The form-field reminder is on in Preferences.
    pub show_form_field_reminder: bool,
    /// Opened without the owner password and something is restricted, and the notice is not turned off (#4035).
    pub secured: bool,
    /// The file was damaged and has been repaired.
    pub repaired: bool,
    /// Offer to lock a signature just placed into the page; false for a digitally signed document.
    pub lock_offer: bool,
    /// Whether the user has configured a valid email address for shared reviews.
    pub review_has_email: bool,
    /// Unpublished local comment changes for the current reviewer (desktop only).
    #[cfg(not(target_arch = "wasm32"))]
    pub review_pending: pdfcraft_engine::shared_review::PendingChanges,
}

/// The notices above the pages, one after another: a file changed on disk first, then what a historical
/// snapshot is, then pages cut at the renderer's limits, then the offer to lock a signature just
/// placed, then the signature status bar, a form's scripts having been turned off, security,
/// forms and warnings. None in full screen.
#[allow(clippy::cognitive_complexity)]
pub(super) fn notices(
    view: &mut DocView,
    doc: &pdfcraft_engine::Document,
    flags: NoticeFlags,
    signed: Option<(&'static str, Tone, &str, String, String)>,
    ui: &mut egui::Ui,
) -> Option<Notice> {
    let NoticeFlags {
        show_form_field_reminder,
        secured,
        repaired,
        lock_offer,
        review_has_email,
        #[cfg(not(target_arch = "wasm32"))]
        review_pending,
    } = flags;
    // Full screen shows the page and nothing else (#1459), so the notice bar above the pages waits
    // until it is left; filling the screen, a bar would push the page past its bottom (#576).
    if view.presenting() {
        return None;
    }
    let info = &doc.info;
    let xfa = doc.xfa.as_ref();
    // The file changed on disk while this document has unsaved changes (#431): ask before
    // replacing it, ahead of every other notice.
    if view.disk_changed {
        let out = bar(
            Tone::Info,
            IconId::new("rotate_cw"),
            tl!("This file changed on disk. Reload shows the new version and drops your unsaved changes; Save replaces it with this version.")
                .to_string(),
        )
        .action(NoticeAction::new(tl!("Reload").to_string()).default_action())
        .dismiss()
        .show(ui);
        if out.dismissed {
            view.disk_changed = false;
        }
        return (out.action == Some(0)).then_some(Notice::Reload);
    }
    // A historical snapshot (View signed version / View revision): what it is, above the
    // signature and security bars, so the tab is never mistaken for the live document.
    if let Some(snap) = view.snapshot.as_ref() {
        let text = if snap.kind == SnapshotKind::SignedVersion {
            crate::i18n::fmt(
                tl!("You are viewing the signed version of “{from}” (revision {rev}). It is a snapshot: changes here won't affect the original."),
                &[("from", &snap.from), ("rev", &snap.revision.to_string())],
            )
        } else {
            crate::i18n::fmt(
                tl!("You are viewing revision {rev} of “{from}”. It is a snapshot: changes here won't affect the original."),
                &[("rev", &snap.revision.to_string()), ("from", &snap.from)],
            )
        };
        let out = bar(Tone::Info, IconId::new("clock"), text).action(NoticeAction::new(tl!("Close").to_string())).show(ui);
        if out.action == Some(0) {
            return Some(Notice::Close);
        }
    }
    // Content cut at the renderer's limits (#623): what is missing is not visible, so the page
    // is named in a bar of its own, which the signature, form and security bars below can't
    // replace and dismissing them doesn't hide. Dismissing it covers the pages cut so far: a
    // page found cut later shows it again.
    if view.cut_pages().iter().any(|p| !view.cut_notice_dismissed.contains(p)) {
        cut_pages_bar(view, ui);
    }
    // A page with any other render warning is named too (#4340), so a fallback colour or a
    // missing image isn't mistaken for the page's real appearance.
    if view.reports.warned_pages().iter().any(|(page, _)| !view.warn_notice_dismissed.contains(page)) {
        warned_pages_bar(view, ui);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(action) = shared_review_bar(view, doc, review_has_email, review_pending, ui) {
        return Some(action);
    }
    #[cfg(target_arch = "wasm32")]
    if let Some(action) = shared_review_bar(view, doc, review_has_email, ui) {
        return Some(action);
    }
    // A signature just placed with Fill & Sign is a comment others can move (#2149): offer to
    // lock it into the page now. `lock_offer` is false for a digitally signed document.
    if lock_offer && !view.lock_offer_dismissed {
        let out = bar(Tone::Info, IconId::new("lock"), tl!("Signature added. Others can move it until it's locked.").to_string())
            .action(NoticeAction::new(tl!("Lock now").to_string()).default_action())
            .dismiss()
            .show(ui);
        if out.dismissed {
            view.lock_offer_dismissed = true;
        }
        if out.action == Some(0) {
            return Some(Notice::LockSignatures);
        }
    }
    if let Some((icon, tone, template, arg, key)) = signed {
        // State-aware dismissal (#8637): a dismissed bar stays hidden while the signature state
        // is unchanged, reloads included, and only it is skipped: the form, security and other
        // notices below take its place. A changed state shows the bar again.
        if view.signature_dismissed.as_deref() != Some(key.as_str()) {
            view.signature_dismissed = None;
            let out = bar(tone, IconId::new(icon), crate::i18n::fmt(tl!(template), &[("by", &arg)]))
                .action(NoticeAction::new(tl!("Signature panel").to_string()))
                .dismiss()
                .show(ui);
            if out.dismissed {
                view.signature_dismissed = Some(key);
                // The notice it hid shows from the next frame.
                ui.ctx().request_repaint();
                return None;
            }
            return (out.action == Some(0)).then_some(Notice::Signatures);
        }
    } else {
        // No signature bar: clear any stale dismissal so a later signature isn't wrongly hidden (#8637).
        view.signature_dismissed = None;
    }
    // A form whose scripts were turned off no longer calculates or answers its buttons: that
    // comes before what else there is to say about the document.
    let scripts_off = doc.xfa_scripts_off();
    let fillable_form = info.fields.iter().any(|f| f.kind != pdfcraft_render::FieldKind::PushButton);
    let ordinary = show_form_field_reminder && fillable_form && !scripts_off && !secured && xfa.is_none() && info.xfa.is_none();
    if view.notice_dismissed && !ordinary {
        return None;
    }
    // What the document is as a form, if it is one: what the bar says first, secured or not.
    let form = if let Some(x) = xfa {
        let lang = crate::i18n::current();
        let pages = crate::i18n::trn(lang, x.pages as u64, "{n} page", "{n} pages");
        let fields = crate::i18n::trn(lang, x.fields as u64, "{n} field", "{n} fields");
        let mut text =
            crate::i18n::fmt(tl!("Dynamic XFA form laid out from its template: {pages}, {fields}."), &[("pages", &pages), ("fields", &fields)]);
        if !x.warnings.is_empty() {
            // The notes are clauses ("a picture is left out"); the first starts a sentence here.
            let notes = x.warnings.join("; ");
            let mut chars = notes.chars();
            text.push(' ');
            text.extend(chars.next().into_iter().flat_map(char::to_uppercase));
            text.push_str(chars.as_str());
            text.push('.');
        }
        Some((IconId::new("text-cursor-input"), Tone::Info, text, true))
    } else if info.xfa == Some(pdfcraft_render::Xfa::Dynamic) {
        Some((
            IconId::new("triangle-alert"),
            Tone::Warn,
            tl!("This is a dynamic XFA form, which PdfCraft can't display yet. What you see is the file's placeholder page.").to_string(),
            false,
        ))
    } else if info.xfa == Some(pdfcraft_render::Xfa::Static) {
        Some((
            IconId::new("text-cursor-input"),
            Tone::Info,
            tl!("XFA form: its fields and its XFA data are kept in step, so other viewers show what you fill in.").to_string(),
            true,
        ))
    } else if fillable_form && (show_form_field_reminder || secured) {
        // Push buttons alone (LaTeX `animate` frames, navigation buttons) leave nothing to fill in.
        Some((
            IconId::new("text-cursor-input"),
            Tone::Info,
            crate::i18n::fmt(tl!("This document contains {n} interactive form fields."), &[("n", &info.fields.len().to_string())]),
            true,
        ))
    } else {
        None
    };
    let msg = if scripts_off {
        Some((IconId::new("triangle-alert"), Tone::Info, crate::js_ui::scripts_off_notice(), true))
    } else if secured {
        // A secured form still says what it is, and keeps Highlight fields: the security
        // sentence follows the form's.
        let security = tl!("This document is secured. Some changes are restricted by its security settings.");
        Some(match form {
            Some((icon, tone, text, fields)) => (icon, tone, format!("{text} {security}"), fields),
            None => (IconId::new("lock"), Tone::Info, security.to_string(), false),
        })
    } else if form.is_some() {
        form
    } else if repaired {
        Some((
            IconId::new("bandage"),
            Tone::Info,
            tl!("This file was damaged and has been repaired. Saving keeps the repaired version.").to_string(),
            false,
        ))
    } else if !info.warnings.is_empty() {
        Some((IconId::new("triangle-alert"), Tone::Warn, info.warnings[0].clone(), false))
    } else {
        None
    };
    let (icon, tone, text, fields) = msg?;
    // What each action returns, by the action's index; `None` is the field highlight toggle.
    let mut results: Vec<Option<Notice>> = Vec::new();
    let mut notice = bar(tone, icon, text).dismiss();
    // Production lays the buttons out right to left, so the bar reads, left to right: Details, Don't show again,
    // Unlock, Security settings, JavaScript Console, then the field highlights next to the dismiss control.
    if repaired && !secured && info.fields.is_empty() {
        notice = notice.action(NoticeAction::new(tl!("Details").to_string()));
        results.push(Some(Notice::Repairs));
    }
    // Only when the bar shows the security message: a form's stopped scripts come first.
    if secured && !scripts_off {
        notice = notice.action(NoticeAction::new(tl!("Don't show again").to_string()));
        results.push(Some(Notice::HideSecured));
    }
    if secured && doc.can_unlock() {
        notice = notice.action(NoticeAction::new(tl!("Unlock…").to_string()).default_action());
        results.push(Some(Notice::Unlock));
    }
    if secured {
        notice = notice.action(NoticeAction::new(tl!("Security settings").to_string()));
        results.push(Some(Notice::Security));
    }
    if scripts_off {
        notice = notice.action(NoticeAction::new(tl!("JavaScript Console").to_string()));
        results.push(Some(Notice::Console));
    }
    if fields {
        let label = if view.session.highlight_fields { tl!("Hide field highlights") } else { tl!("Highlight fields") };
        notice = notice.action(NoticeAction::new(label.to_string()));
        results.push(None);
    }
    let out = notice.show(ui);
    if out.dismissed {
        if ordinary {
            return Some(Notice::DismissFormReminder);
        }
        view.notice_dismissed = true;
    }
    let taken = results.into_iter().nth(out.action?)?;
    Some(taken.unwrap_or_else(|| {
        view.session.highlight_fields = !view.session.highlight_fields;
        Notice::FieldHighlights(view.session.highlight_fields)
    }))
}

/// The notice naming the pages whose content was cut at the renderer's limits (#623).
fn cut_pages_bar(view: &mut DocView, ui: &mut egui::Ui) {
    let cut = view.cut_pages();
    let Some(&first) = cut.first() else { return };
    let page = first.saturating_add(1).to_string();
    let n = cut.len();
    let text = if n == 1 {
        crate::i18n::fmt(
            tl!("Page {page} holds more content than PdfCraft can read: part of it isn't drawn, and only part of its text can be found or copied."),
            &[("page", &page)],
        )
    } else {
        crate::i18n::fmt(
            tl!(
                "{n} pages hold more content than PdfCraft can read, page {page} first: parts of them aren't drawn, and only part of their text can be found or copied."
            ),
            &[("n", &n.to_string()), ("page", &page)],
        )
    };
    if bar(Tone::Warn, IconId::new("triangle-alert"), text).dismiss().show(ui).dismissed {
        view.cut_notice_dismissed.extend(cut);
    }
}

/// The bar naming pages with a render warning other than content truncation (#4340): a colour
/// painted in a fallback colour, a malformed indexed image, or a Type 3 font spaced by its own
/// procedures. Dismissing it covers the pages warned so far; a page warned later shows it again.
fn warned_pages_bar(view: &mut DocView, ui: &mut egui::Ui) {
    let warned = view.reports.warned_pages();
    let Some((first, kinds)) = warned.iter().find(|(page, _)| !view.warn_notice_dismissed.contains(page)) else { return };
    let page = first.saturating_add(1).to_string();
    let what = kinds
        .iter()
        .map(|kind| match kind {
            pdfcraft_render::RenderWarning::ColourFallback => {
                tl!("a colour couldn't be computed, so part of the page is painted in a fallback colour")
            }
            pdfcraft_render::RenderWarning::MalformedIndexedImage => {
                tl!("an image's colour table is malformed, so it may be drawn wrongly or not at all")
            }
            pdfcraft_render::RenderWarning::Type3WidthsMissing => {
                tl!("a Type 3 font has no widths, so its glyphs are spaced by their procedures")
            }
            // Content truncation has its own bar above, which also covers search and copy.
            pdfcraft_render::RenderWarning::ContentTruncated => tl!("part of the content isn't drawn"),
        })
        .collect::<Vec<_>>()
        .join("; ");
    let n = warned.len();
    let text = if n == 1 {
        crate::i18n::fmt(tl!("Page {page}: {what}."), &[("page", &page), ("what", &what)])
    } else {
        crate::i18n::fmt(
            tl!("{n} pages have render warnings, page {page} first: {what}."),
            &[("n", &n.to_string()), ("page", &page), ("what", &what)],
        )
    };
    if bar(Tone::Warn, IconId::new("triangle-alert"), text).dismiss().show(ui).dismissed {
        view.warn_notice_dismissed.extend(warned.iter().map(|(page, _)| *page));
    }
}

/// The Shared Review bar shown above shared-review PDFs until dismissed.
#[cfg(not(target_arch = "wasm32"))]
fn shared_review_bar(
    view: &mut DocView,
    doc: &pdfcraft_engine::Document,
    has_email: bool,
    pending: pdfcraft_engine::shared_review::PendingChanges,
    ui: &mut egui::Ui,
) -> Option<Notice> {
    let meta = doc.shared_review()?;
    if view.shared_review.bar_dismissed {
        return None;
    }
    let state = &view.shared_review;
    let needs_folder = crate::shared_review::effective_folder(meta, state).is_none();
    let text = shared_review_bar_text(state, doc.shared_review_sync(), pending, has_email, needs_folder);
    let tone = if state.blocked_deletes > 0 || state.last_error.is_some() { Tone::Warn } else { Tone::Info };
    let mut notice = bar(tone, IconId::new("messages-square"), text).dismiss();
    let mut results = Vec::new();
    if needs_folder || state.last_error.is_some() {
        notice = notice.action(NoticeAction::new(tl!("Choose folder…").to_string()));
        results.push(Notice::ReviewChooseFolder);
    }
    if !has_email {
        notice = notice.action(NoticeAction::new(tl!("Set email…").to_string()));
        results.push(Notice::ReviewSetEmail);
    }
    if state.blocked_deletes > 0 {
        notice = notice.action(NoticeAction::new(tl!("Publish anyway").to_string()).default_action());
        results.push(Notice::ReviewPublish { force_delete: true });
    }
    notice = notice.action(NoticeAction::new(tl!("Check for new comments").to_string()));
    results.push(Notice::ReviewCheck);
    let mut publish = NoticeAction::new(tl!("Publish comments").to_string());
    if pending.total() > 0 && state.blocked_deletes == 0 && has_email {
        publish = publish.default_action();
    }
    notice = notice.action(publish);
    results.push(Notice::ReviewPublish { force_delete: false });
    let out = notice.show(ui);
    if out.dismissed {
        view.shared_review.bar_dismissed = true;
    }
    out.action.and_then(|idx| results.into_iter().nth(idx))
}

#[cfg(not(target_arch = "wasm32"))]
fn shared_review_bar_text(
    state: &crate::SharedReviewViewState,
    tracker: &pdfcraft_engine::shared_review::SyncTracker,
    pending: pdfcraft_engine::shared_review::PendingChanges,
    has_email: bool,
    needs_folder: bool,
) -> String {
    let lang = crate::i18n::current();
    match state.busy {
        Some(crate::ReviewBusy::Checking) => return tl!("Shared review: checking for new comments…").to_string(),
        Some(crate::ReviewBusy::Publishing) => return tl!("Shared review: publishing comments…").to_string(),
        None => {}
    }
    if state.blocked_deletes > 0 {
        return crate::i18n::trn(
            lang,
            state.blocked_deletes as u64,
            "Shared review: {n} deleted comment has replies from other reviewers and was kept on the server.",
            "Shared review: {n} deleted comments have replies from other reviewers and were kept on the server.",
        );
    }
    if let Some(error) = state.last_error.as_deref() {
        return crate::i18n::fmt(tl!("Shared review: {error}"), &[("error", error)]);
    }
    if needs_folder {
        return tl!("Shared review: choose the shared review folder to check for and publish comments.").to_string();
    }
    if !has_email {
        return match state.last_status.as_deref() {
            Some(status) => crate::i18n::fmt(tl!("Shared review: {status} Set your email to publish comments."), &[("status", status)]),
            None => tl!("Shared review: set your email to publish your comments.").to_string(),
        };
    }
    if pending.total() > 0 {
        let count = crate::i18n::trn(lang, pending.total() as u64, "{n} unpublished change", "{n} unpublished changes");
        return match state.last_status.as_deref() {
            Some(status) => crate::i18n::fmt(tl!("Shared review: {count} ({status})."), &[("count", &count), ("status", status)]),
            None => crate::i18n::fmt(tl!("Shared review: {count} ready to publish."), &[("count", &count)]),
        };
    }
    if let Some(status) = state.last_status.as_deref() {
        return crate::i18n::fmt(tl!("Shared review: {status}"), &[("status", status)]);
    }
    if tracker.synced_once {
        tl!("Shared review: comments are up to date.").to_string()
    } else {
        tl!("Shared review: check for new comments or publish yours.").to_string()
    }
}

#[cfg(target_arch = "wasm32")]
fn shared_review_bar(view: &mut DocView, doc: &pdfcraft_engine::Document, has_email: bool, ui: &mut egui::Ui) -> Option<Notice> {
    doc.shared_review()?;
    if view.shared_review.bar_dismissed {
        return None;
    }
    let text = tl!("Shared review: syncing with a shared review folder is available in the desktop app.").to_string();
    let mut notice = bar(Tone::Info, IconId::new("messages-square"), text).dismiss();
    let mut results = Vec::new();
    if !has_email {
        notice = notice.action(NoticeAction::new(tl!("Set email…").to_string()));
        results.push(Notice::ReviewSetEmail);
    }
    let out = notice.show(ui);
    if out.dismissed {
        view.shared_review.bar_dismissed = true;
    }
    out.action.and_then(|idx| results.into_iter().nth(idx))
}
