//! Shared review (SMB / shared folder) background synchronization and per-document UI state.
//!
//! All folder reads and writes run off the UI thread on [`PdfCraftApp::review_jobs`] (desktop
//! only) so slow or unreachable network shares never freeze the window. On `wasm32`, the commands
//! explain cleanly that shared-folder sync is available in the desktop app.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use pdfcraft_engine::DocId;
#[cfg(not(target_arch = "wasm32"))]
use pdfcraft_engine::shared_review::{
    PreparedPull, PublishPlan, PublishRequest, ReviewFileInput, ReviewerIdentity, SharedReviewMetadata, SyncPullReport, SyncTracker,
    datetime_from_unix, plan_publish_xml, prepare_shared_review_pull,
};

use crate::PdfCraftApp;

/// Maximum single reviewer XML size read from a shared review folder (16 MiB).
#[cfg(not(target_arch = "wasm32"))]
const MAX_REVIEW_XML_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum merge-only retries when local edits race with an off-thread shared-review pull.
#[cfg(not(target_arch = "wasm32"))]
const MAX_PULL_RETRIES: u8 = 3;

/// Cached reviewer XML file keyed by filename, reused when `(modified, len)` is unchanged.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
pub(crate) struct CachedReviewXml {
    pub(crate) modified: Option<std::time::SystemTime>,
    pub(crate) len: u64,
    pub(crate) input: ReviewFileInput,
}

/// Per-folder XML metadata cache ignored by `PartialEq` so [`SharedReviewViewState`] keeps its
/// value-equality semantics.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, Default)]
pub(crate) struct ReviewXmlCache {
    pub(crate) folder: String,
    pub(crate) files: HashMap<String, CachedReviewXml>,
}

#[cfg(not(target_arch = "wasm32"))]
impl PartialEq for ReviewXmlCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Eq for ReviewXmlCache {}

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
    /// Cached reviewer XML files for the current shared review folder.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) xml_cache: ReviewXmlCache,
}

/// Result delivered by [`PdfCraftApp::review_jobs`] back to the UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) enum ReviewJobResult {
    Check { auto: bool, retries_left: u8, result: Result<Box<CheckOutcome>, String> },
    Publish { force_delete: bool, result: Result<Box<PublishOutcome>, String> },
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct CheckOutcome {
    prepared: PreparedPull,
    files: Vec<ReviewFileInput>,
    cache: ReviewXmlCache,
}

#[cfg(not(target_arch = "wasm32"))]
struct CheckJob {
    cos: pdfcraft_cos::Document,
    tracker: SyncTracker,
    base_content_generation: u64,
    folder: String,
    my_filename: Option<String>,
    prev_cache: ReviewXmlCache,
    lang: crate::i18n::Lang,
}

#[cfg(not(target_arch = "wasm32"))]
struct MergeOnlyJob {
    cos: pdfcraft_cos::Document,
    tracker: SyncTracker,
    base_content_generation: u64,
    files: Vec<ReviewFileInput>,
    cache: ReviewXmlCache,
    lang: crate::i18n::Lang,
}

#[cfg(not(target_arch = "wasm32"))]
struct RetryMerge {
    auto: bool,
    retries_left: u8,
    files: Vec<ReviewFileInput>,
    cache: ReviewXmlCache,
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
fn read_cached_review_file(
    entry: &std::fs::DirEntry,
    my_filename: Option<&str>,
    prev_cache: &HashMap<String, CachedReviewXml>,
) -> Option<(String, CachedReviewXml)> {
    if !entry.file_type().ok()?.is_file() {
        return None;
    }
    let filename = entry.file_name().to_string_lossy().into_owned();
    if !is_review_xml_filename(&filename) {
        return None;
    }
    let path = entry.path();
    let meta = entry.metadata().or_else(|_| std::fs::metadata(&path)).ok()?;
    let len = meta.len();
    if len > MAX_REVIEW_XML_BYTES {
        log::warn!("skipping oversized shared-review XML file: {}", path.display());
        return None;
    }
    let modified = meta.modified().ok();
    let is_mine = my_filename.is_some_and(|mine| filename.eq_ignore_ascii_case(mine));
    let input = if let Some(cached) = prev_cache.get(&filename)
        && modified.is_some()
        && cached.modified == modified
        && cached.len == len
    {
        let mut reused = cached.input.clone();
        reused.is_mine = is_mine;
        reused
    } else {
        let bytes = std::fs::read(&path).ok()?;
        ReviewFileInput { filename: filename.clone(), xml: decode_xml_bytes(&bytes), is_mine }
    };
    Some((filename, CachedReviewXml { modified, len, input }))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_review_dir(
    dir: &Path,
    my_filename: Option<&str>,
    prev_cache: &HashMap<String, CachedReviewXml>,
    cancel: &craft::host::queue::Cancel,
    lang: crate::i18n::Lang,
) -> Result<(Vec<ReviewFileInput>, HashMap<String, CachedReviewXml>), String> {
    crate::i18n::set_current(lang);
    let entries = std::fs::read_dir(dir).map_err(|e| {
        crate::i18n::fmt(
            tl!("Couldn't reach the shared review folder ({path}): {error}"),
            &[("path", &dir.display().to_string()), ("error", &e.to_string())],
        )
    })?;
    let mut files = Vec::new();
    let mut next_cache = HashMap::with_capacity(prev_cache.len());
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(tl!("Shared review check was cancelled.").to_string());
        }
        let Ok(entry) = entry else { continue };
        let Some((filename, cached)) = read_cached_review_file(&entry, my_filename, prev_cache) else { continue };
        files.push(cached.input.clone());
        next_cache.insert(filename, cached);
    }
    files.sort_by(|a, b| a.filename.cmp(&b.filename));
    Ok((files, next_cache))
}

#[cfg(not(target_arch = "wasm32"))]
fn run_check_job(job: CheckJob, cancel: &craft::host::queue::Cancel) -> Result<CheckOutcome, String> {
    crate::i18n::set_current(job.lang);
    let empty = HashMap::new();
    let prev_files = if job.prev_cache.folder == job.folder { &job.prev_cache.files } else { &empty };
    let (files, next_files) = read_review_dir(Path::new(&job.folder), job.my_filename.as_deref(), prev_files, cancel, job.lang)?;
    if cancel.is_cancelled() {
        return Err(tl!("Shared review check was cancelled.").to_string());
    }
    let prepared = prepare_shared_review_pull(job.cos, job.tracker, &files, job.base_content_generation).map_err(|e| e.to_string())?;
    Ok(CheckOutcome { prepared, files, cache: ReviewXmlCache { folder: job.folder, files: next_files } })
}

#[cfg(not(target_arch = "wasm32"))]
fn run_merge_only_job(job: MergeOnlyJob, cancel: &craft::host::queue::Cancel) -> Result<CheckOutcome, String> {
    crate::i18n::set_current(job.lang);
    if cancel.is_cancelled() {
        return Err(tl!("Shared review check was cancelled.").to_string());
    }
    let prepared = prepare_shared_review_pull(job.cos, job.tracker, &job.files, job.base_content_generation).map_err(|e| e.to_string())?;
    Ok(CheckOutcome { prepared, files: job.files, cache: job.cache })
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
    fn prepare_check_job(&mut self, id: DocId, auto: bool) -> Option<CheckJob> {
        let meta = self.session.get(id).and_then(|d| d.shared_review()).cloned()?;
        if self.views.iter().any(|v| v.id == id && v.shared_review.busy.is_some()) {
            if !auto {
                self.notify_tr("Shared review sync is already running");
            }
            return None;
        }
        let folder = self.views.iter().find(|v| v.id == id).and_then(|v| effective_folder(&meta, &v.shared_review).map(str::to_owned));
        let Some(folder) = folder else {
            if !auto {
                let err = tl!("Choose the shared review folder first.").to_string();
                self.set_review_error(id, err);
                self.notify_tr("Choose the shared review folder first");
            }
            return None;
        };
        if let Err(why) = crate::agent_scope::check(Path::new(&folder), crate::agent_scope::FileUse::Read) {
            if !auto {
                self.set_review_error(id, why.clone());
                self.notify(why);
            }
            return None;
        }
        self.session.ensure_scan_complete(id);
        let (snapshot, permitted, read_only_reason) = {
            let doc = self.session.get(id)?;
            (doc.shared_review_pull_snapshot(), doc.allows_annotation() || doc.allows_modification(), doc.read_only_reason.clone())
        };
        let Some((cos, tracker, base_content_generation)) = snapshot else {
            if !auto {
                let err = read_only_reason.unwrap_or_else(|| tl!("This document is read-only.").to_string());
                self.set_review_error(id, err.clone());
                self.notify(err);
            }
            return None;
        };
        if !permitted {
            if !auto {
                let err = pdfcraft_engine::EditError::NotPermitted("commenting").to_string();
                self.set_review_error(id, err.clone());
                self.notify(err);
            }
            return None;
        }
        let prev_cache = self.views.iter().find(|v| v.id == id).map(|v| v.shared_review.xml_cache.clone()).unwrap_or_default();
        let my_filename = self.comment_prefs.review_identity().and_then(|ident| ident.xml_filename().ok());
        Some(CheckJob { cos, tracker, base_content_generation, folder, my_filename, prev_cache, lang: crate::i18n::current() })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_shared_review_check_inner(&mut self, ctx: &egui::Context, id: DocId, auto: bool) {
        let Some(job) = self.prepare_check_job(id, auto) else { return };
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = Some(ReviewBusy::Checking);
            v.shared_review.last_error = None;
        }
        let lang = job.lang;
        self.review_jobs.submit(id, Default::default(), move |cancel| {
            let result = pdfcraft_engine::guard(|| run_check_job(job, cancel).map(Box::new)).unwrap_or_else(|m| {
                crate::i18n::set_current(lang);
                Err(crate::i18n::fmt(tl!("That didn't work: an internal error stopped it ({m})."), &[("m", m.as_str())]))
            });
            ReviewJobResult::Check { auto, retries_left: MAX_PULL_RETRIES, result }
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
                v.shared_review.xml_cache = ReviewXmlCache::default();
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
                ReviewJobResult::Check { auto, retries_left, result } => {
                    self.apply_shared_review_check(ctx, finished.key, auto, retries_left, result);
                }
                ReviewJobResult::Publish { force_delete, result } => self.apply_shared_review_publish(finished.key, force_delete, result),
            }
        }
        if any {
            ctx.request_repaint();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fail_shared_review_check(&mut self, id: DocId, auto: bool, err: String) {
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.last_error = Some(err.clone());
            if !auto {
                v.shared_review.bar_dismissed = false;
            }
        }
        if !auto {
            self.notify(err);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn retry_shared_review_merge(&mut self, ctx: &egui::Context, id: DocId, retry: RetryMerge) {
        if retry.retries_left == 0 {
            let err = tl!("Document changed repeatedly while syncing shared review comments. Try again.").to_string();
            self.fail_shared_review_check(id, retry.auto, err);
            return;
        }
        let Some((cos, tracker, base_content_generation)) = self.session.get(id).and_then(pdfcraft_engine::Document::shared_review_pull_snapshot)
        else {
            return;
        };
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = Some(ReviewBusy::Checking);
            v.shared_review.last_error = None;
        }
        let lang = crate::i18n::current();
        let job = MergeOnlyJob { cos, tracker, base_content_generation, files: retry.files, cache: retry.cache, lang };
        let auto = retry.auto;
        let next_retries = retry.retries_left - 1;
        self.review_jobs.submit(id, Default::default(), move |cancel| {
            let result = pdfcraft_engine::guard(|| run_merge_only_job(job, cancel).map(Box::new)).unwrap_or_else(|m| {
                crate::i18n::set_current(lang);
                Err(crate::i18n::fmt(tl!("That didn't work: an internal error stopped it ({m})."), &[("m", m.as_str())]))
            });
            ReviewJobResult::Check { auto, retries_left: next_retries, result }
        });
        ctx.request_repaint();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn apply_shared_review_check(&mut self, ctx: &egui::Context, id: DocId, auto: bool, retries_left: u8, result: Result<Box<CheckOutcome>, String>) {
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.busy = None;
        }
        if self.session.get(id).is_none() {
            return;
        }
        let CheckOutcome { prepared, files, cache } = match result {
            Ok(outcome) => *outcome,
            Err(err) => {
                self.fail_shared_review_check(id, auto, err);
                return;
            }
        };
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.xml_cache = cache.clone();
        }
        let report = match self.session.commit_shared_review_pull(id, prepared) {
            Ok(Some(report)) => report,
            Ok(None) => {
                self.retry_shared_review_merge(ctx, id, RetryMerge { auto, retries_left, files, cache });
                return;
            }
            Err(e) => {
                self.fail_shared_review_check(id, auto, e.to_string());
                return;
            }
        };
        let changed = report.added > 0 || report.updated > 0 || report.removed > 0;
        if changed && let Some(doc) = self.session.get(id) {
            let impact = doc.last_edit_impact();
            for v in self.views.iter_mut().filter(|v| v.id == id) {
                v.apply_edit_impact(ctx, &doc.info, impact, None);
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
        let written_name = outcome.wrote.then(|| outcome.plan.target_filename.clone());
        let _ = self.session.mark_shared_review_published(id, outcome.plan.synced_mine, outcome.plan.mine_fingerprints);
        for v in self.views.iter_mut().filter(|v| v.id == id) {
            v.shared_review.last_error = None;
            v.shared_review.last_status = Some(status.clone());
            v.shared_review.blocked_deletes = blocked;
            if blocked > 0 {
                v.shared_review.bar_dismissed = false;
            }
            if let Some(name) = written_name.as_deref() {
                v.shared_review.xml_cache.files.retain(|k, _| !k.eq_ignore_ascii_case(name));
            }
        }
        self.notify(status);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use craft::host::queue::Cancel;

    use super::{CachedReviewXml, ReviewXmlCache, SharedReviewViewState, read_review_dir};

    fn temp_review_dir(tag: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pdfcraft-review-cache-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let created = std::fs::create_dir_all(&path);
        assert!(created.is_ok(), "create temp dir: {created:?}");
        path
    }

    #[test]
    fn xml_cache_reuses_unchanged_files_updates_is_mine_and_ignores_eq() {
        let dir = temp_review_dir("reuse");
        let alice_path = dir.join("alice.at.example.com.xml");
        let bob_path = dir.join("bob.at.example.com.xml");
        std::fs::write(&alice_path, "<rss><channel/></rss>").unwrap();
        std::fs::write(&bob_path, "<rss><channel><title>Bob</title></channel></rss>").unwrap();

        let cancel = Cancel::new();
        let (files1, mut cache1) = read_review_dir(&dir, None, &HashMap::new(), &cancel, crate::i18n::Lang::EN).unwrap();
        assert_eq!(files1.len(), 2);
        assert!(files1.iter().all(|f| !f.is_mine));

        // Poison cached XML content while keeping real `(modified, len)` to prove cache hit skips disk read.
        let bob_entry = cache1.get_mut("bob.at.example.com.xml").expect("bob cached");
        bob_entry.input.xml = "SENTINEL_CACHED".into();

        let (files2, cache2) = read_review_dir(&dir, Some("bob.at.example.com.xml"), &cache1, &cancel, crate::i18n::Lang::EN).unwrap();
        let bob2 = files2.iter().find(|f| f.filename == "bob.at.example.com.xml").unwrap();
        assert_eq!(bob2.xml, "SENTINEL_CACHED", "unchanged file must reuse cached XML without re-reading");
        assert!(bob2.is_mine, "is_mine must refresh even on cache hit");

        // Changing file length invalidates the cache entry and reads fresh content.
        std::fs::write(&bob_path, "<rss><channel><title>Bob updated</title></channel></rss>").unwrap();
        let (files3, cache3) = read_review_dir(&dir, Some("bob.at.example.com.xml"), &cache2, &cancel, crate::i18n::Lang::EN).unwrap();
        let bob3 = files3.iter().find(|f| f.filename == "bob.at.example.com.xml").unwrap();
        assert!(bob3.xml.contains("Bob updated"));

        // Removing a file drops it from the returned cache.
        std::fs::remove_file(&alice_path).unwrap();
        let (files4, cache4) = read_review_dir(&dir, Some("bob.at.example.com.xml"), &cache3, &cancel, crate::i18n::Lang::EN).unwrap();
        assert_eq!(files4.len(), 1);
        assert!(!cache4.contains_key("alice.at.example.com.xml"));

        // SharedReviewViewState equality ignores xml_cache.
        let mut s1 = SharedReviewViewState::default();
        let s2 = SharedReviewViewState::default();
        s1.xml_cache = ReviewXmlCache {
            folder: dir.to_string_lossy().into_owned(),
            files: HashMap::from([(
                "k".into(),
                CachedReviewXml {
                    modified: None,
                    len: 1,
                    input: pdfcraft_engine::shared_review::ReviewFileInput { filename: "k".into(), xml: String::new(), is_mine: false },
                },
            )]),
        };
        assert_eq!(s1, s2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
