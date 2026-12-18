//! Shared review (SMB / shared folder) background synchronization and per-document UI state.
//!
//! All folder reads and writes run off the UI thread on [`PdfCraftApp::review_jobs`] (desktop
//! only) so slow or unreachable network shares never freeze the window. On `wasm32`, the commands
//! explain cleanly that shared-folder sync is available in the desktop app.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashSet;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use pdfcraft_engine::DocId;
#[cfg(not(target_arch = "wasm32"))]
use pdfcraft_engine::shared_review::{
    PublishPlan, PublishRequest, ReviewFileInput, ReviewerIdentity, SharedReviewMetadata, SyncPullReport, SyncTracker, datetime_from_unix,
    plan_publish_xml,
};

use crate::PdfCraftApp;

/// Maximum single reviewer XML size read from a shared review folder (16 MiB).
#[cfg(not(target_arch = "wasm32"))]
const MAX_REVIEW_XML_BYTES: u64 = 16 * 1024 * 1024;

/// Background shared-review operation currently in flight for a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewBusy {
    Checking,
    Publishing,
}

/// Per-document UI state for an open shared-review PDF (never persisted).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SharedReviewViewState {
    /// Optional user-selected local or mounted folder overriding `meta.server_dir`.
    pub folder_override: Option<String>,
    /// Background check or publish operation currently running, if any.
    pub busy: Option<ReviewBusy>,
    /// Short status line from the latest completed check or publish.
    pub last_status: Option<String>,
    /// Error from the latest check or publish attempt (cleared on retry or success).
    pub last_error: Option<String>,
    /// Number of deleted local comments kept on the server because other reviewers replied to them.
    pub blocked_deletes: usize,
    /// Whether the user dismissed the Shared Review notice bar for this tab.
    pub bar_dismissed: bool,
}

/// Result delivered by [`PdfCraftApp::review_jobs`] back to the UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) enum ReviewJobResult {
    Check { auto: bool, result: Result<Vec<ReviewFileInput>, String> },
    Publish { force_delete: bool, result: Result<Box<PublishOutcome>, String> },
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct PublishOutcome {
    plan: PublishPlan,
    wrote: bool,
}

#[cfg(not(target_arch = "wasm32"))]
struct PublishJob {
    cos: pdfcraft_cos::Document,
    meta: SharedReviewMetadata,
    pdf_name: String,
    identity: ReviewerIdentity,
    tracker: SyncTracker,
    folder: PathBuf,
    unix: i64,
    offset: i32,
    force_delete: bool,
    backup_root: Option<PathBuf>,
    lang: crate::i18n::Lang,
}

/// The folder path used for shared-review I/O on this platform, if directly reachable.
///
/// An explicit folder override always wins. Otherwise Windows reaches `smb://` UNC paths directly,
/// while macOS and Linux require mounting the share and choosing its local folder.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn effective_folder<'a>(meta: &'a SharedReviewMetadata, state: &'a SharedReviewViewState) -> Option<&'a str> {
    if let Some(override_dir) = state.folder_override.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(override_dir);
    }
    let dir = meta.server_dir.trim();
    if dir.is_empty() {
        return None;
    }
    #[cfg(not(windows))]
    if meta.mode == pdfcraft_engine::shared_review::ReviewMode::SharedSmb && dir.starts_with(r"\\") {
        return None;
    }
    Some(dir)
}

#[cfg(not(target_arch = "wasm32"))]
fn is_review_xml_filename(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xml") && !lower.ends_with(".tmp") && !lower.ends_with(".bak")
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_xml_bytes(bytes: &[u8]) -> String {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(trimmed).into_owned()
}

#[cfg(not(target_arch = "wasm32"))]
fn read_review_dir(
    dir: &Path,
    my_filename: Option<&str>,
    cancel: &craft::host::queue::Cancel,
    lang: crate::i18n::Lang,
) -> Result<Vec<ReviewFileInput>, String> {
    crate::i18n::set_current(lang);
    let entries = std::fs::read_dir(dir).map_err(|e| {
        crate::i18n::fmt(
            tl!("Couldn't reach the shared review folder ({path}): {error}"),
            &[("path", &dir.display().to_string()), ("error", &e.to_string())],
        )
    })?;
    let mut files = Vec::new();
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(tl!("Shared review check was cancelled.").to_string());
        }
        let Ok(entry) = entry else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().into_owned();
        if !is_review_xml_filename(&filename) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.len() > MAX_REVIEW_XML_BYTES {
            log::warn!("skipping oversized shared-review XML file: {}", path.display());
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let xml = decode_xml_bytes(&bytes);
        let is_mine = my_filename.is_some_and(|mine| filename.eq_ignore_ascii_case(mine));
        files.push(ReviewFileInput { filename, xml, is_mine });
    }
    files.sort_by(|a, b| a.filename.cmp(&b.filename));
    Ok(files)
}

#[cfg(not(target_arch = "wasm32"))]
struct FolderPublishInputs {
    existing_my: Option<(Vec<u8>, String)>,
    other_xmls: Vec<(String, String)>,
}

#[cfg(not(target_arch = "wasm32"))]
fn read_folder_for_publish(dir: &Path, expected_filename: &str) -> Result<FolderPublishInputs, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| {
        crate::i18n::fmt(
            tl!("Couldn't reach the shared review folder ({path}): {error}"),
            &[("path", &dir.display().to_string()), ("error", &e.to_string())],
        )
    })?;
    let mut existing_my = None;
    let mut other_xmls = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().into_owned();
        if !is_review_xml_filename(&filename) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.len() > MAX_REVIEW_XML_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let xml = decode_xml_bytes(&bytes);
        if filename.eq_ignore_ascii_case(expected_filename) {
            existing_my = Some((bytes, xml));
        } else {
            other_xmls.push((filename, xml));
        }
    }
    other_xmls.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(FolderPublishInputs { existing_my, other_xmls })
}

#[cfg(not(target_arch = "wasm32"))]
fn sanitize_backup_key(review_id: &str, folder: &Path) -> String {
    let raw = if !review_id.trim().is_empty() {
        review_id.trim().to_owned()
    } else {
        folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    };
    let cleaned: String = raw.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).take(64).collect();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '_') { "review".to_owned() } else { cleaned }
}

#[cfg(not(target_arch = "wasm32"))]
fn backup_existing_xml(
    backup_root: &Path,
    review_id: &str,
    folder: &Path,
    filename: &str,
    now: chrono::DateTime<chrono::FixedOffset>,
    prev_bytes: &[u8],
) {
    let key = sanitize_backup_key(review_id, folder);
    let stamp = now.format("%Y%m%d_%H%M%S");
    let dir = backup_root.join(key);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("couldn't create shared-review backup folder {}: {e}", dir.display());
        return;
    }
    let backup_path = dir.join(format!("{stamp}__{filename}"));
    if let Err(e) = std::fs::write(&backup_path, prev_bytes) {
        log::warn!("couldn't write shared-review backup {}: {e}", backup_path.display());
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_review_xml(target_path: &Path, filename: &str, bytes: &[u8]) -> Result<(), String> {
    if craft::atomic::atomic_write(target_path, bytes).is_ok() {
        return Ok(());
    }
    // Some restricted SMB shares forbid atomic rename over an existing file; fall back to a
    // direct write so the user's XML can still be updated without leaving a `.tmp` file behind.
    std::fs::write(target_path, bytes)
        .map_err(|e| crate::i18n::fmt(tl!("Couldn't write {name}: {error}"), &[("name", filename), ("error", &e.to_string())]))
}

#[cfg(not(target_arch = "wasm32"))]
fn run_publish_job(job: PublishJob) -> Result<PublishOutcome, String> {
    crate::i18n::set_current(job.lang);
    let expected_filename = job.identity.xml_filename().map_err(|e| e.to_string())?;
    let FolderPublishInputs { existing_my, other_xmls } = read_folder_for_publish(&job.folder, &expected_filename)?;
    let now = datetime_from_unix(job.unix, job.offset);
    let req = PublishRequest {
        review: &job.meta,
        pdf_name: &job.pdf_name,
        identity: &job.identity,
        existing_my_xml: existing_my.as_ref().map(|(_, xml)| xml.as_str()),
        other_xmls: &other_xmls,
        tracker: &job.tracker,
        now,
        force_delete: job.force_delete,
    };
    let plan = plan_publish_xml(&job.cos, &req).map_err(|e| e.to_string())?;
    // Hard safety guard: never write to any file other than the current reviewer's `{email}.xml`.
    if plan.target_filename != expected_filename {
        return Err(tl!("Refused to publish: the target file name did not match your email.").to_string());
    }
    if let Some(xml) = plan.xml.as_deref() {
        if let (Some(backup_root), Some((prev_bytes, _))) = (job.backup_root.as_deref(), existing_my.as_ref()) {
            backup_existing_xml(backup_root, &job.meta.review_id, &job.folder, &expected_filename, now, prev_bytes);
        }
        let target_path = job.folder.join(&expected_filename);
        write_review_xml(&target_path, &expected_filename, xml.as_bytes())?;
    }
    Ok(PublishOutcome { wrote: plan.xml.is_some(), plan })
}

#[cfg(not(target_arch = "wasm32"))]
fn format_pull_summary(report: &SyncPullReport) -> String {
    let lang = crate::i18n::current();
    let mut parts = Vec::new();
    if report.added > 0 {
        parts.push(crate::i18n::fmt(tl!("{n} added"), &[("n", &report.added.to_string())]));
    }
    if report.updated > 0 {
        parts.push(crate::i18n::fmt(tl!("{n} updated"), &[("n", &report.updated.to_string())]));
    }
    if report.removed > 0 {
        parts.push(crate::i18n::fmt(tl!("{n} removed"), &[("n", &report.removed.to_string())]));
    }
    if parts.is_empty() {
        if report.total_server_items == 0 {
            tl!("No comments on the server yet.").to_string()
        } else {
            crate::i18n::trn(lang, report.total_server_items as u64, "Up to date ({n} comment).", "Up to date ({n} comments).")
        }
    } else {
        crate::i18n::fmt(tl!("Comments synced: {summary}."), &[("summary", &parts.join(", "))])
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn format_publish_summary(plan: &PublishPlan, blocked: usize, wrote: bool) -> String {
    let lang = crate::i18n::current();
    let kept = if blocked > 0 {
        Some(crate::i18n::trn(
            lang,
            blocked as u64,
            "Kept {n} deleted comment on the server because another reviewer replied to it.",
            "Kept {n} deleted comments on the server because other reviewers replied to them.",
        ))
    } else {
        None
    };
    if !wrote {
        return kept.unwrap_or_else(|| tl!("All your comments are already published.").to_string());
    }
    let mut parts = Vec::new();
    if !plan.added.is_empty() {
        parts.push(crate::i18n::fmt(tl!("{n} added"), &[("n", &plan.added.len().to_string())]));
    }
    if !plan.updated.is_empty() {
        parts.push(crate::i18n::fmt(tl!("{n} updated"), &[("n", &plan.updated.len().to_string())]));
    }
    if !plan.deleted.is_empty() {
        parts.push(crate::i18n::fmt(tl!("{n} deleted"), &[("n", &plan.deleted.len().to_string())]));
    }
    let mut msg = crate::i18n::fmt(tl!("Published comments: {summary}."), &[("summary", &parts.join(", "))]);
    if let Some(kept) = kept {
        msg.push(' ');
        msg.push_str(&kept);
    }
    msg
}

impl PdfCraftApp {
    /// Start a background check for new comments in document `id`'s shared review folder.
    pub(crate) fn start_shared_review_check(&mut self, ctx: &egui::Context, id: DocId) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (ctx, id);
            self.notify_tr("Syncing with a shared review folder is available in the desktop app");
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.start_shared_review_check_inner(ctx, id, false);
    }

    /// Automatically start a background check when a shared-review PDF opens (desktop only).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn maybe_auto_check_shared_review(&mut self, ctx: &egui::Context, id: DocId) {
        if !self.comment_prefs.auto_check_shared_review {
            return;
        }
        let Some(meta) = self.session.get(id).and_then(|d| d.shared_review()).cloned() else { return };
        let Some(state) = self.views.iter().find(|v| v.id == id).map(|v| &v.shared_review) else { return };
        let Some(folder) = effective_folder(&meta, state) else { return };
        if crate::agent_scope::check(Path::new(folder), crate::agent_scope::FileUse::Read).is_err() {
            return;
        }
        self.start_shared_review_check_inner(ctx, id, true);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_shared_review_check_inner(&mut self, ctx: &egui::Context, id: DocId, auto: bool) {
        let Some(meta) = self.session.get(id).and_then(|d| d.shared_review()).cloned() else { return };
        if self.views.iter().any(|v| v.id == id && v.shared_review.busy.is_some()) {
            if !auto {
                self.notify_tr("Shared review sync is already running");
            }
            return;
        }
        let folder = self.views.iter().find(|v| v.id == id).and_then(|v| effective_folder(&meta, &v.shared_review).map(str::to_owned));
        let Some(folder) = folder else {
            if !auto {
                let err = tl!("Choose the shared review folder first.").to_string();
                self.set_review_error(id, err);
                self.notify_tr("Choose the shared review folder first");
            }
            return;
        };
        if let Err(why) = crate::agent_scope::check(Path::new(&folder), crate::agent_scope::FileUse::Read) {
            if !auto {
                self.set_review_error(id, why.clone());
                self.notify(why);
            }
            return;
        }
        let my_filename = self.comment_prefs.review_identity().and_then(|ident| ident.xml_filename().ok());
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = Some(ReviewBusy::Checking);
            v.shared_review.last_error = None;
        }
        let lang = crate::i18n::current();
        self.review_jobs.submit(id, Default::default(), move |cancel| {
            let result = pdfcraft_engine::guard(|| read_review_dir(Path::new(&folder), my_filename.as_deref(), cancel, lang)).unwrap_or_else(|m| {
                crate::i18n::set_current(lang);
                Err(crate::i18n::fmt(tl!("That didn't work: an internal error stopped it ({m})."), &[("m", m.as_str())]))
            });
            ReviewJobResult::Check { auto, result }
        });
        ctx.request_repaint();
    }

    /// Start publishing the current reviewer's local comments in document `id` to the shared review folder.
    pub(crate) fn start_shared_review_publish(&mut self, ctx: &egui::Context, id: DocId, force_delete: bool) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (ctx, id, force_delete);
            self.notify_tr("Syncing with a shared review folder is available in the desktop app");
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(job) = self.prepare_publish_job(id, force_delete) else { return };
            for v in self.views.iter_mut().filter(|v| v.id == id) {
                v.shared_review.busy = Some(ReviewBusy::Publishing);
                v.shared_review.last_error = None;
                v.shared_review.blocked_deletes = 0;
            }
            let lang = job.lang;
            self.review_jobs.submit(id, Default::default(), move |_| {
                let result = pdfcraft_engine::guard(|| run_publish_job(job).map(Box::new)).unwrap_or_else(|m| {
                    crate::i18n::set_current(lang);
                    Err(crate::i18n::fmt(tl!("That didn't work: an internal error stopped it ({m})."), &[("m", m.as_str())]))
                });
                ReviewJobResult::Publish { force_delete, result }
            });
            ctx.request_repaint();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_publish_job(&mut self, id: DocId, force_delete: bool) -> Option<PublishJob> {
        if self.views.iter().any(|v| v.id == id && v.shared_review.busy.is_some()) {
            self.notify_tr("Shared review sync is already running");
            return None;
        }
        let Some(identity) = self.comment_prefs.review_identity() else {
            self.set_review_error(id, tl!("Set your email for shared reviews before publishing.").to_string());
            self.notify_tr("Set your email for shared reviews in Preferences before publishing");
            return None;
        };
        let target_filename = match identity.xml_filename() {
            Ok(name) => name,
            Err(e) => {
                self.set_review_error(id, e.to_string());
                self.notify(e.to_string());
                return None;
            }
        };
        let doc = self.session.get(id)?;
        let meta = doc.shared_review()?.clone();
        let folder = self.views.iter().find(|v| v.id == id).and_then(|v| effective_folder(&meta, &v.shared_review).map(str::to_owned));
        let Some(folder) = folder else {
            self.set_review_error(id, tl!("Choose the shared review folder first.").to_string());
            self.notify_tr("Choose the shared review folder first");
            return None;
        };
        let folder_path = PathBuf::from(&folder);
        let target_path = folder_path.join(&target_filename);
        if let Err(why) = crate::agent_scope::check(&folder_path, crate::agent_scope::FileUse::Read)
            .and_then(|()| crate::agent_scope::check(&folder_path, crate::agent_scope::FileUse::Write))
            .and_then(|()| crate::agent_scope::check(&target_path, crate::agent_scope::FileUse::Write))
        {
            self.set_review_error(id, why.clone());
            self.notify(why);
            return None;
        }
        let Some(cos) = doc.shared_review_cos_snapshot() else {
            let err = tl!("This document is read-only and cannot be published.").to_string();
            self.set_review_error(id, err.clone());
            self.notify(err);
            return None;
        };
        let tracker = doc.shared_review_sync().clone();
        let pdf_name = doc.name.clone();
        let (unix, offset) = self.session.current_review_time();
        Some(PublishJob {
            cos,
            meta,
            pdf_name,
            identity,
            tracker,
            folder: folder_path,
            unix,
            offset,
            force_delete,
            backup_root: self.shared_review_backup_dir(),
            lang: crate::i18n::current(),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn shared_review_backup_dir(&self) -> Option<PathBuf> {
        self.settings.as_ref()?;
        let dir = crate::settings::resolution().dir.as_ref()?.join("shared-review-backups");
        crate::agent_scope::check(&dir, crate::agent_scope::FileUse::Write).ok()?;
        Some(dir)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn set_review_error(&mut self, id: DocId, error: String) {
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.last_error = Some(error.clone());
            v.shared_review.bar_dismissed = false;
        }
    }

    /// Open a native folder picker to choose the shared review folder for document `id`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn choose_shared_review_folder(&mut self, id: DocId) {
        let title = tl!("Choose shared review folder").to_string();
        self.pick_first(craft::host::PickRequest::folder("shared_review").title(title), None, move |app, ctx, path| {
            let folder = path.to_string_lossy().into_owned();
            if folder.trim().is_empty() {
                return;
            }
            for v in app.views.iter_mut().filter(|v| v.id == id) {
                v.shared_review.folder_override = Some(folder.clone());
                v.shared_review.last_error = None;
                v.shared_review.bar_dismissed = false;
            }
            app.start_shared_review_check(ctx, id);
        });
    }

    /// Poll finished shared-review check/publish jobs and apply them on the UI thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn poll_shared_review_jobs(&mut self, ctx: &egui::Context) {
        let mut any = false;
        while let Some(finished) = self.review_jobs.try_recv() {
            any = true;
            match finished.result {
                ReviewJobResult::Check { auto, result } => self.apply_shared_review_check(ctx, finished.key, auto, result),
                ReviewJobResult::Publish { force_delete, result } => self.apply_shared_review_publish(finished.key, force_delete, result),
            }
        }
        if any {
            ctx.request_repaint();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn apply_shared_review_check(&mut self, ctx: &egui::Context, id: DocId, auto: bool, result: Result<Vec<ReviewFileInput>, String>) {
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = None;
        }
        if self.session.get(id).is_none() {
            return;
        }
        let files = match result {
            Ok(files) => files,
            Err(err) => {
                for v in self.views.iter_mut().filter(|v| v.id == id) {
                    v.shared_review.last_error = Some(err.clone());
                    if !auto {
                        v.shared_review.bar_dismissed = false;
                    }
                }
                if !auto {
                    self.notify(err);
                }
                return;
            }
        };
        let report = match self.session.sync_shared_review_pull(id, &files) {
            Ok(report) => report,
            Err(e) => {
                let err = e.to_string();
                self.set_review_error(id, err.clone());
                if !auto {
                    self.notify(err);
                }
                return;
            }
        };
        let changed = report.added > 0 || report.updated > 0 || report.removed > 0;
        if changed && let Some(info) = self.session.get(id).map(|d| d.info.clone()) {
            for v in self.views.iter_mut().filter(|v| v.id == id) {
                v.document_changed(ctx, &info);
            }
        }
        let status = format_pull_summary(&report);
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.last_error = None;
            v.shared_review.last_status = Some(status.clone());
        }
        if changed {
            self.notify(status);
        } else if !auto {
            self.notify_tr("No new comments found");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn apply_shared_review_publish(&mut self, id: DocId, force_delete: bool, result: Result<Box<PublishOutcome>, String>) {
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = None;
        }
        if self.session.get(id).is_none() {
            return;
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                self.set_review_error(id, err.clone());
                self.notify(err);
                return;
            }
        };
        let blocked =
            if force_delete { 0 } else { outcome.plan.blocked_deletes.iter().map(|w| w.target_uuid.as_str()).collect::<HashSet<_>>().len() };
        let status = format_publish_summary(&outcome.plan, blocked, outcome.wrote);
        let _ = self.session.mark_shared_review_published(id, outcome.plan.synced_mine, outcome.plan.mine_fingerprints);
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.last_error = None;
            v.shared_review.last_status = Some(status.clone());
            v.shared_review.blocked_deletes = blocked;
            if blocked > 0 {
                v.shared_review.bar_dismissed = false;
            }
        }
        self.notify(status);
    }
}
