use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use craft::dialogs::save::{Compare, SaveDocument, SaveStep, WriteId};
#[cfg(not(target_arch = "wasm32"))]
use craft::host::queue::Priority;
use craft::host::{FileFilter, WriteIntent};
#[cfg(target_arch = "wasm32")]
use craft::host::{PickId, PickRequest, Picked};
#[cfg(not(target_arch = "wasm32"))]
use craft::platform::watch::{FileStamp, content_digest};
#[cfg(not(target_arch = "wasm32"))]
use craft::ui::dialog::{DialogId, PromptChoice, StandardPrompt};
use pdfcraft_engine::DocId;
#[cfg(not(target_arch = "wasm32"))]
use pdfcraft_engine::{PreparedSave, SaveJobInput, Session};

use super::PdfCraftApp;
#[cfg(not(target_arch = "wasm32"))]
use super::SaveTarget;

/// Where a save writes, on the web. The desktop's is the framework save flow's
/// (`craft::dialogs::save::SaveTarget`); craft-dialogs builds only natively (rfd's blocking panels,
/// threads), so the web keeps the same three answers here.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveTarget {
    /// File › Save: the document's own file; asks for one when it has none.
    InPlace,
    /// File › Save As: always asks; the document takes the new file.
    As,
    /// File › Save a Copy: always asks; the document keeps its own file.
    Copy,
}

/// A web save the browser's save picker holds ([`craft::host::Files::save`]): the bytes went with the
/// request, so the answer only says where they ended up.
#[cfg(target_arch = "wasm32")]
struct BrowserSave {
    ticket: PickId,
    snapshot: DeliverySnapshot,
}

#[cfg(any(target_arch = "wasm32", test))]
struct DeliverySnapshot {
    id: DocId,
    generation: u64,
    reload_generation: u64,
    base: Arc<Vec<u8>>,
    bytes: Arc<Vec<u8>>,
    redactions: usize,
    redaction_lineage: Arc<Vec<u64>>,
}

/// What runs once a save has ended one way or the other, given the context of the pass it ends on.
type SaveThen = Box<dyn FnOnce(&mut PdfCraftApp, &egui::Context)>;

/// The background save currently writing on [`PdfCraftApp::save_jobs`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct InFlightSave {
    id: DocId,
    write_id: Option<WriteId>,
    dest: PathBuf,
    dest_text: String,
    target: SaveTarget,
    name: String,
    after: Option<SaveThen>,
    failed: Option<SaveThen>,
    base_saved: Arc<Vec<u8>>,
    redactions: usize,
    redaction_lineage: Arc<Vec<u64>>,
}

/// Successful serialization and disk write delivered from [`PdfCraftApp::save_jobs`].
#[cfg(not(target_arch = "wasm32"))]
struct SaveJobOk {
    prepared: PreparedSave,
    to_page: bool,
    stamp: Option<FileStamp>,
    digest: [u8; 32],
}

/// Why a background save failed before the UI thread committed it.
#[cfg(not(target_arch = "wasm32"))]
enum SaveJobError {
    /// Serializing or validating the PDF bytes failed (`Session::execute_save_job`).
    Engine(String),
    /// Writing the file through the host's file service failed.
    Write(String),
}

/// Result delivered by [`PdfCraftApp::save_jobs`] back to the UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct SaveJobOutcome {
    write_id: Option<WriteId>,
    result: Result<SaveJobOk, SaveJobError>,
}

/// Inputs moved onto a worker lane (or run inline in headless tests) for one native save write.
#[cfg(not(target_arch = "wasm32"))]
struct SaveWorkerTask {
    input: SaveJobInput,
    host: Arc<craft::host::Host>,
    guard: Option<crate::agent_scope::Guard>,
    dest: PathBuf,
    intent: WriteIntent,
    write_id: Option<WriteId>,
}

/// Serializes, checks, writes and stamps one native save off the UI thread.
#[cfg(not(target_arch = "wasm32"))]
fn run_save_job(task: SaveWorkerTask) -> SaveJobOutcome {
    let SaveWorkerTask { input, host, guard, dest, intent, write_id } = task;
    let prepared = match Session::execute_save_job(input) {
        Ok(prepared) => prepared,
        Err(e) => return SaveJobOutcome { write_id, result: Err(SaveJobError::Engine(e.to_string())) },
    };
    let to_page = match crate::agent_scope::confine(guard.as_ref(), || host.files().write(&dest, &prepared.bytes, intent)) {
        Ok(to_page) => to_page,
        Err(e) => return SaveJobOutcome { write_id, result: Err(SaveJobError::Write(e.to_string())) },
    };
    // Take the file's stamp and bytes digest off the UI thread so `FileWatch` never re-reads a
    // large PDF from disk on the main thread after our own write.
    let stamp = if to_page { None } else { FileStamp::at(&dest) };
    let digest = content_digest(&prepared.bytes);
    SaveJobOutcome { write_id, result: Ok(SaveJobOk { prepared, to_page, stamp, digest }) }
}

/// A save held back by [`Dialog::LockSignatures`](crate::Dialog::LockSignatures) (#2149).
pub struct PendingLock {
    pub id: DocId,
    target: SaveTarget,
    /// What was to run once the document is written (close its tab, quit).
    after: SaveThen,
    /// What runs when the save does not happen after all.
    // PLAN: a cancelled Lock signatures dialog drops this without running it (`dialogs.rs`, pdf-hub-w2): run it there
    failed: SaveThen,
}

/// The save under way. The framework's save flow runs one at a time, so one slot holds what the
/// request needs across the passes its picker or changed-on-disk question takes.
pub struct PendingSave {
    key: DocId,
    /// What runs once the document is written (close its tab, quit); never when the save fails
    /// or is cancelled.
    after: Option<SaveThen>,
    /// What runs when the save is cancelled, does not start or fails (a close that waited on it
    /// stops); never when it succeeds.
    failed: Option<SaveThen>,
    /// Whether the content held applied redactions, and whether it restored saved ones, when the
    /// save proposed its name: a change while the picker was open makes that name wrong.
    // PLAN: the decision names `(usize, usize)` counts; the rule compares these two facts, as the old continuation did (`save.rs:112-113`), so a further Apply alone does not ask again
    // The web asks nothing between the name and the write: its bytes go with the picker.
    #[cfg(not(target_arch = "wasm32"))]
    redactions: (bool, bool),
    /// The changed-on-disk question on screen, answered in [`PdfCraftApp::save_flow_pass`].
    #[cfg(not(target_arch = "wasm32"))]
    prompt: Option<DialogId>,
    /// The browser's save picker, on the web.
    #[cfg(target_arch = "wasm32")]
    browser: Option<BrowserSave>,
}

impl PendingSave {
    /// The changed-on-disk question is on screen or answered and not yet taken: the document must
    /// stay the version the user was asked about until the save takes the answer.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn asking(&self) -> bool {
        self.prompt.is_some()
    }
}

impl PdfCraftApp {
    /// Save the active document. Returns `true` if it was written.
    pub fn save_active(&mut self, ctx: &egui::Context, target: SaveTarget) -> bool {
        match self.active {
            Some(i) => self.save_view(ctx, i, target),
            None => false,
        }
    }

    /// Save the document shown in tab `index`. Returns `true` if it was written now. When it has
    /// to ask (where to save, or whether to replace a file changed on disk) it returns `false`
    /// and saves on a later pass, once the user has answered.
    pub fn save_view(&mut self, ctx: &egui::Context, index: usize, target: SaveTarget) -> bool {
        self.save_then(ctx, index, target, |_, _| {}, |_, _| {})
    }

    /// [`Self::save_view`], then `after` once the document is written: now, or on a later pass
    /// when the user had to answer first. `after` never runs when the save fails or is cancelled;
    /// `failed` runs then, and when the save cannot start, and never otherwise.
    // PLAN: `editing/close.rs:160` (pdf-shell-w15) passes the new `failed` argument
    pub(crate) fn save_then(
        &mut self,
        ctx: &egui::Context,
        index: usize,
        target: SaveTarget,
        after: impl FnOnce(&mut Self, &egui::Context) + 'static,
        failed: impl FnOnce(&mut Self, &egui::Context) + 'static,
    ) -> bool {
        // What's typed in a field is part of what's saved (#166).
        if let Some(id) = self.views.get(index).map(|v| v.id)
            && !self.commit_typing_in(ctx, id)
        {
            failed(self, ctx);
            return false;
        }
        let Some(id) = self.views.get(index).map(|v| v.id) else {
            failed(self, ctx);
            return false;
        };
        // A signature just placed with Fill & Sign is a removable comment unless it is flattened:
        // ask once whether to lock it into the page (#2149). Only while a Fill & Sign mark is still
        // there (undo may have taken it away), and never on a digitally signed document: locking
        // changes page content in an update, which validators report as a change after signing.
        let still_marked = self.session.get(id).is_some_and(|d| d.info.annotations.iter().any(|a| a.fill_sign));
        let signed = self.session.get(id).is_some_and(|d| d.is_signed());
        let answered = self.lock_answered.take() == Some(id);
        if self.ask_to_lock_signatures
            && !self.flatten_fill_sign_on_save
            && self.placed_signatures.contains(&id)
            && still_marked
            && !signed
            && !answered
        {
            crate::dialogs::signature::ask_lock(self, PendingLock { id, target, after: Box::new(after), failed: Box::new(failed) });
            return false;
        }
        let Some(doc) = self.session.get(id) else {
            failed(self, ctx);
            return false;
        };
        let (name, path, saved) = (doc.name.clone(), doc.path.clone(), doc.file_bytes());
        // After Apply redactions, Save asks where and proposes the name with `_Redacted`.
        let redacted = self.views.get(index).is_some_and(|v| v.redactions_applied > 0);
        let not_delivered = self.views.get(index).is_some_and(|v| v.redactions_applied > v.redactions_downloaded);
        let name = if redacted { pdfcraft_engine::redacted_file_name(&name) } else { name };
        // Undo past a saved Apply redactions brings back content that the file on disk has
        // redacted: ask where instead of writing it over that file.
        let unredacted = self.views.get(index).is_some_and(|v| restores_saved_redactions(v, self.session.get(v.id)));
        // The restored content is not a redacted copy: propose the name without `_Redacted`, so
        // the dialog's default is not the redacted file.
        let name = if unredacted && !redacted { unredacted_file_name(&name) } else { name };
        // A path read back from a recovery sidecar is not written until a save confirms it:
        // anyone who can write the recovery folder can name any file there (#3923). An email
        // attachment's temporary copy asks too: that is the flow's own rule.
        let target = if not_delivered || unredacted || self.recovered_paths.contains(&id) { SaveTarget::As } else { target };
        let pending = PendingSave {
            key: id,
            after: Some(Box::new(after)),
            failed: Some(Box::new(failed)),
            #[cfg(not(target_arch = "wasm32"))]
            redactions: (redacted, unredacted),
            #[cfg(not(target_arch = "wasm32"))]
            prompt: None,
            #[cfg(target_arch = "wasm32")]
            browser: None,
        };
        self.start_save(ctx, pending, name, path, saved, target)
    }

    /// Hands the save to the framework's save flow: the picker, the changed-on-disk question, then the write.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_save(
        &mut self,
        ctx: &egui::Context,
        mut pending: PendingSave,
        name: String,
        path: Option<String>,
        saved: Arc<Vec<u8>>,
        target: SaveTarget,
    ) -> bool {
        let document = SaveDocument {
            key: pending.key,
            name,
            path: path.map(PathBuf::from),
            extension: "pdf".into(),
            filters: vec![FileFilter::new("PDF", &["pdf"])],
            purpose: if target == SaveTarget::As { crate::confined_files::SAVE_AS_PURPOSE } else { "document" }.into(),
            saved: Some(saved),
            // The picker starts where the save flow's rule puts it, as before.
            directory: None,
        };
        let step = self.save_flow.start(self.host.files(), &self.watch, document, target);
        if step == SaveStep::Busy {
            self.notify_tr("Finish the save in progress before starting another.");
            if let Some(failed) = pending.failed.take() {
                failed(self, ctx);
            }
            return false;
        }
        self.pending_save = Some(pending);
        self.run_save_step(ctx, step)
    }

    /// The web's save: the document's own file goes to the page or the downloads now; anything else
    /// is written through the browser's save picker ([`craft::host::Files::save`], the platform's
    /// BrowserFiles), which falls back to a download, and answers on a later pass
    /// ([`Self::save_flow_pass`]). Nothing on the page can change behind the app's back, so there is
    /// no changed-on-disk question.
    #[cfg(target_arch = "wasm32")]
    fn start_save(
        &mut self,
        ctx: &egui::Context,
        mut pending: PendingSave,
        name: String,
        path: Option<String>,
        _saved: Arc<Vec<u8>>,
        target: SaveTarget,
    ) -> bool {
        let id = pending.key;
        if self.pending_save.is_some() {
            self.notify_tr("Finish the save in progress before starting another.");
            if let Some(failed) = pending.failed.take() {
                failed(self, ctx);
            }
            return false;
        }
        if let Some(saved) = self.save_to_host(ctx, id, &name, target) {
            let then = if saved { pending.after.take() } else { pending.failed.take() };
            if let Some(then) = then {
                then(self, ctx);
            }
            return saved;
        }
        if target == SaveTarget::InPlace
            && let Some(path) = path
        {
            let saved = self.save_doc_to(ctx, id, Path::new(&path), target);
            let then = if saved { pending.after.take() } else { pending.failed.take() };
            if let Some(then) = then {
                then(self, ctx);
            }
            return saved;
        }
        let Some((_, bytes)) = self.document_bytes(ctx, id, target, None) else {
            if let Some(failed) = pending.failed.take() {
                failed(self, ctx);
            }
            return false;
        };
        let file_name = if name.to_ascii_lowercase().ends_with(".pdf") { name } else { format!("{name}.pdf") };
        let mut request = PickRequest::save("document").file_name(file_name).suggested_extension("pdf");
        request.filters = vec![FileFilter::new("PDF", &["pdf"])];
        let Some(snapshot) = self.delivery_snapshot(id, bytes) else {
            if let Some(failed) = pending.failed.take() {
                failed(self, ctx);
            }
            return false;
        };
        let ticket = self.host.files().save(request, snapshot.bytes.to_vec());
        pending.browser = Some(BrowserSave { ticket, snapshot });
        self.pending_save = Some(pending);
        false
    }

    /// Deliver through a connected embedding page; `None` leaves an unhosted save to the picker.
    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn save_to_host(&mut self, ctx: &egui::Context, id: DocId, name: &str, target: SaveTarget) -> Option<bool> {
        self.host_save.as_ref()?;
        let Some((_, bytes)) = self.document_bytes(ctx, id, target, None) else { return Some(false) };
        let snapshot = if target == SaveTarget::Copy { None } else { self.delivery_snapshot(id, bytes.clone()) };
        if target != SaveTarget::Copy && snapshot.is_none() {
            return Some(false);
        }
        let result = self.host_save.as_ref()?(name, &bytes, target != SaveTarget::InPlace);
        match (result, snapshot) {
            (Ok(()), None) => Some(true),
            (Ok(()), Some(snapshot)) => Some(self.finish_delivery(ctx, snapshot, None)),
            (Err(e), _) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", name), ("e", &e)]);
                Some(false)
            }
        }
    }

    /// The browser's save picker answered: where the bytes went, a failure or a cancel.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn save_flow_pass(&mut self, ctx: &egui::Context) {
        let Some(ticket) = self.pending_save.as_ref().and_then(|p| p.browser.as_ref()).map(|b| b.ticket) else { return };
        let Some(picked) = self.host.files().take_answer(ticket) else { return };
        let Some(mut pending) = self.pending_save.take() else { return };
        let Some(browser) = pending.browser.take() else { return };
        let id = pending.key;
        let name = self.session.get(id).map(|d| d.name.clone()).unwrap_or_default();
        let saved = match picked {
            // The picker wrote the file the user chose; the document takes its name.
            Picked::Saved { path, .. } => {
                let saved = self.finish_delivery(ctx, browser.snapshot, Some(path.to_string_lossy().into_owned()));
                if saved {
                    self.notify_fmt("Saved {name}", &[("name", &short_name(&path))]);
                }
                saved
            }
            // A download names no file the app could write again: the document keeps its own.
            Picked::Downloaded(file) => {
                let saved = self.finish_delivery(ctx, browser.snapshot, None);
                if saved {
                    self.notify_fmt("Downloaded {name}", &[("name", &file)]);
                }
                saved
            }
            Picked::Failed(e) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e)]);
                false
            }
            // Open answers never come to a save.
            Picked::Cancelled | Picked::Unavailable(_) | Picked::Paths(_) | Picked::Contents(_) => false,
        };
        let then = if saved { pending.after.take() } else { pending.failed.take() };
        if let Some(then) = then {
            then(self, ctx);
        }
    }

    /// Each pass: the save picker's answer, and the changed-on-disk question's. Neither is the
    /// frame's input: both are taken once from where they wait, so a second pass in a frame finds
    /// nothing the first took, and no answer is applied twice.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn save_flow_pass(&mut self, ctx: &egui::Context) {
        self.poll_save_jobs(ctx);
        if let Some(step) = self.save_flow.take_pick(self.host.files(), &self.watch) {
            self.run_save_step(ctx, step);
        }
        let Some(prompt) = self.pending_save.as_ref().and_then(|p| p.prompt) else { return };
        let Some(result) = self.dialogs.take_by_id::<StandardPrompt>(prompt) else { return };
        if let Some(pending) = self.pending_save.as_mut() {
            pending.prompt = None;
        }
        let step = match result.ok().map(|answer| answer.choice) {
            // Replace: write over the version on disk.
            Some(PromptChoice::Proceed) => self.save_flow.replace(),
            // Save As…: leave that version alone and ask where to put this one.
            Some(PromptChoice::Alternate) => self.save_flow.save_elsewhere(self.host.files()),
            _ => match self.save_flow.cancel(self.host.files()) {
                Some(step) => step,
                None => return,
            },
        };
        self.run_save_step(ctx, step);
    }

    /// Carry out what the save flow asked for next. Returns `true` if the document was written.
    #[cfg(not(target_arch = "wasm32"))]
    fn run_save_step(&mut self, ctx: &egui::Context, step: SaveStep<DocId>) -> bool {
        match step {
            SaveStep::Write { key, path, target, .. } => self.write_step(ctx, key, &path, target),
            SaveStep::AskChangedOnDisk { key, .. } => {
                // The file on disk is another version than the document came from (#2166).
                let name = self.session.get(key).map(|d| d.name.clone()).unwrap_or_default();
                // Production's wording and buttons: Save anyway is an ordinary answer, not a red Replace.
                let message = crate::i18n::fmt(
                    tl!("“{name}” changed on disk after it was opened or last saved. Saving now replaces that newer version with this one."),
                    &[("name", &name)],
                );
                let prompt = StandardPrompt::custom(message)
                    .title(tl!("Save over the changed file?").to_string())
                    .button(PromptChoice::Proceed, tl!("Save anyway").to_string())
                    .button(PromptChoice::Alternate, tl!("Save as…").to_string())
                    .button(PromptChoice::Cancel, tl!("Cancel").to_string())
                    // Production's order: Save as… between Cancel and Save anyway.
                    .alternate_role(craft::ui::sections::DialogRole::Alternative);
                let prompt = crate::dialogs::host::open(self, prompt);
                if let Some(pending) = self.pending_save.as_mut().filter(|p| p.key == key) {
                    pending.prompt = Some(prompt);
                }
                false
            }
            SaveStep::Cancelled { key } => {
                if let Some(failed) = self.pending_save.take_if(|p| p.key == key).and_then(|p| p.failed) {
                    failed(self, ctx);
                }
                false
            }
            SaveStep::Picking | SaveStep::Busy => false,
        }
    }

    /// The flow's Write step: prepare document `id`, write it to `path` (off the UI thread on the
    /// desktop app, inline in headless `with_host` tests), then run what waited on the save.
    #[cfg(not(target_arch = "wasm32"))]
    fn write_step(&mut self, ctx: &egui::Context, id: DocId, path: &Path, target: SaveTarget) -> bool {
        // An Apply redactions or an Undo of one while the picker was open makes the name it
        // proposed wrong: ask again with the name for the current content.
        let asked = self.pending_save.as_ref().filter(|p| p.key == id).map(|p| p.redactions);
        if let Some(asked) = asked
            && let Some(index) = self
                .views
                .iter()
                .position(|v| v.id == id && (v.redactions_applied > 0, restores_saved_redactions(v, self.session.get(v.id))) != asked)
        {
            let (after, failed) = self.pending_save.take().map(|p| (p.after, p.failed)).unwrap_or_default();
            let write_id = self.save_flow.running_write();
            let _ = self.save_flow.cancel(self.host.files());
            if let Some(write_id) = write_id {
                self.save_flow.abandoned(write_id);
            }
            return self.save_then(
                ctx,
                index,
                SaveTarget::As,
                move |app, ctx| {
                    if let Some(after) = after {
                        after(app, ctx);
                    }
                },
                move |app, ctx| {
                    if let Some(failed) = failed {
                        failed(app, ctx);
                    }
                },
            );
        }
        let pending = self.pending_save.take_if(|p| p.key == id);
        let (after, failed) = pending.map(|p| (p.after, p.failed)).unwrap_or_default();
        let write_id = self.save_flow.running_write();
        let Some((input, name, base_saved, redactions, redaction_lineage)) = self.prepare_save_write(ctx, id, path, target) else {
            self.fail_save_flow(id, write_id);
            if let Some(failed) = failed {
                failed(self, ctx);
            }
            return false;
        };
        let dest = path.to_path_buf();
        let dest_text = dest.to_string_lossy().into_owned();
        let intent = if target == SaveTarget::InPlace { WriteIntent::Save } else { WriteIntent::SaveAs };
        let task = SaveWorkerTask { input, host: self.host.clone(), guard: self.agent_scope(), dest: dest.clone(), intent, write_id };
        let in_flight = InFlightSave { id, write_id, dest, dest_text, target, name, after, failed, base_saved, redactions, redaction_lineage };
        if !self.async_saves {
            let outcome = run_save_job(task);
            return self.complete_save_job(ctx, in_flight, outcome);
        }
        self.in_flight_save = Some(in_flight);
        self.save_jobs.submit(id, Priority::VISIBLE, move |_| run_save_job(task));
        // Poll once immediately so `InlineJobs` completes synchronously inside `save_view`.
        self.poll_save_jobs(ctx)
    }
}

#[cfg(not(target_arch = "wasm32"))]
type PreparedSaveWrite = (SaveJobInput, String, Arc<Vec<u8>>, usize, Arc<Vec<u64>>);

impl PdfCraftApp {
    /// UI-thread pre-flight for a native save: commits open typing, runs Fill & Sign flattening
    /// and `WillSave` actions, checks agent confinement, and takes a fast CoW save snapshot.
    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_save_write(&mut self, ctx: &egui::Context, id: DocId, dest: &Path, target: SaveTarget) -> Option<PreparedSaveWrite> {
        // Save As answers on a later pass: commit what was typed meanwhile, too (#166), even if
        // another tab is active by then.
        self.session.ensure_scan_complete(id);
        if !self.commit_typing_in(ctx, id) || !self.flatten_fill_sign_for_save(ctx, id) {
            return None;
        }
        let dest_text = dest.to_string_lossy().into_owned();
        if let Err(e) = crate::agent_scope::check(dest, crate::agent_scope::FileUse::Write) {
            self.notify_fmt("Couldn't save {name}: {e}", &[("name", &dest_text), ("e", &e)]);
            return None;
        }
        let recovered = self.recovered_paths.contains(&id);
        let Some((name, full)) = self.session.get(id).map(|d| {
            // Save As to another file and a recovered document are clean copies, without earlier
            // revisions that may retain deleted pages or replaced text (#2165, #3923). A signed
            // document stays incremental so its signatures keep covering the file.
            let full = (target != SaveTarget::InPlace || recovered)
                && !d.path.as_deref().is_some_and(|p| crate::same_file(p, &dest_text))
                && d.read_only_reason.is_none()
                && !d.is_signed();
            (d.name.clone(), full)
        }) else {
            self.notify_tr("The document was closed before it could be saved.");
            return None;
        };
        self.run_document_actions(ctx, id, pdfcraft_engine::js::DocumentScriptEvent::WillSave);
        let Some((base_saved, redaction_lineage)) = self.session.get(id).map(|d| (d.saved_bytes(), d.redaction_lineage())) else {
            self.notify_tr("The document was closed before it could be saved.");
            return None;
        };
        let redactions = self.views.iter().find(|v| v.id == id).map_or(0, |v| v.redactions_applied);
        match self.session.prepare_save_job(id, full) {
            Ok(input) => Some((input, name, base_saved, redactions, redaction_lineage)),
            Err(e) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                None
            }
        }
    }

    /// Drain completed background saves from [`Self::save_jobs`] and finalize them on the UI thread.
    /// Returns `true` if a save completed and committed cleanly during this poll.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn poll_save_jobs(&mut self, ctx: &egui::Context) -> bool {
        let mut any_saved = false;
        let mut any_finished = false;
        while let Some(finished) = self.save_jobs.try_recv() {
            any_finished = true;
            let outcome = finished.result;
            let matching = self.in_flight_save.as_ref().is_some_and(|f| f.id == finished.key && f.write_id == outcome.write_id);
            let Some(in_flight) = matching.then(|| self.in_flight_save.take()).flatten() else {
                if let Some(write_id) = outcome.write_id {
                    self.save_flow.failed_id(write_id);
                }
                continue;
            };
            if self.complete_save_job(ctx, in_flight, outcome) {
                any_saved = true;
            }
        }
        if any_finished {
            ctx.request_repaint();
        }
        any_saved
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fail_save_flow(&mut self, id: DocId, write_id: Option<WriteId>) {
        if let Some(write_id) = write_id {
            self.save_flow.failed_id(write_id);
        } else {
            self.save_flow.failed(&id);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn complete_save_job(&mut self, ctx: &egui::Context, mut in_flight: InFlightSave, outcome: SaveJobOutcome) -> bool {
        let ok = match outcome.result {
            Ok(ok) => ok,
            Err(err) => {
                self.fail_save_flow(in_flight.id, in_flight.write_id);
                match err {
                    SaveJobError::Engine(e) => {
                        self.notify_fmt("Couldn't save {name}: {e}", &[("name", &in_flight.name), ("e", &e)]);
                    }
                    SaveJobError::Write(e) => {
                        self.notify_fmt("Couldn't save {name}: {e}", &[("name", &in_flight.dest_text), ("e", &e)]);
                    }
                }
                if let Some(failed) = in_flight.failed.take() {
                    failed(self, ctx);
                }
                return false;
            }
        };
        // Windows: a tab opened from an attachment keeps its parent's Mark-of-the-Web (#7888).
        let stamp = if !ok.to_page && self.attachment_zones.contains_key(&in_flight.id) {
            self.mark_written_from(in_flight.id, &in_flight.dest);
            FileStamp::at(&in_flight.dest).or(ok.stamp)
        } else {
            ok.stamp
        };
        // Our own write is not a change on disk to reload (#431), and the flow is free again.
        self.record_save_written(&in_flight, stamp, ok.digest);
        let saved = self.commit_save_outcome(ctx, &in_flight, ok.prepared, ok.to_page);
        let then = if saved { in_flight.after.take() } else { in_flight.failed.take() };
        if let Some(then) = then {
            then(self, ctx);
        }
        saved
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn record_save_written(&mut self, in_flight: &InFlightSave, stamp: Option<FileStamp>, digest: [u8; 32]) {
        if let Some(write_id) = in_flight.write_id {
            self.save_flow.written_id_stamped_digest(
                &mut self.watch,
                write_id,
                in_flight.id,
                &in_flight.dest,
                Compare::Bytes,
                stamp.map(|s| (s, digest)),
            );
        } else {
            self.save_flow.written(&mut self.watch, in_flight.id, &in_flight.dest);
        }
        if self.session.get(in_flight.id).is_none() {
            self.watch.forget(&in_flight.id);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn handle_stale_save(&mut self, in_flight: &InFlightSave, reload_generation: u64) {
        let id = in_flight.id;
        if let Some(doc) = self.session.get(id)
            && doc.reload_generation() == reload_generation
            && Arc::ptr_eq(&doc.saved_bytes(), &in_flight.base_saved)
        {
            for view in self.views.iter_mut().filter(|view| view.id == id) {
                view.redactions_downloaded = in_flight.redactions;
                view.redactions_delivered_lineage = in_flight.redaction_lineage.clone();
            }
        }
        self.notify_tr("An earlier version was saved.");
        #[cfg(target_os = "macos")]
        crate::macos_association::repair(&in_flight.dest);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn commit_save_outcome(&mut self, ctx: &egui::Context, in_flight: &InFlightSave, prepared: PreparedSave, to_page: bool) -> bool {
        let id = in_flight.id;
        let Some(doc) = self.session.get(id) else {
            return false;
        };
        let pending_typing = self.views.iter().enumerate().any(|(i, view)| view.id == id && self.has_unsaved_typing(i));
        let stale = pending_typing
            || doc.content_generation() != prepared.content_generation
            || doc.reload_generation() != prepared.reload_generation
            || !Arc::ptr_eq(&doc.saved_bytes(), &in_flight.base_saved);
        if stale {
            self.handle_stale_save(in_flight, prepared.reload_generation);
            return false;
        }
        let path = (in_flight.target != SaveTarget::Copy).then(|| in_flight.dest_text.clone());
        match self.session.commit_saved(id, prepared, path) {
            Ok(needs_view_refresh) => {
                self.forget_recovery(id);
                self.placed_signatures.remove(&id);
                // Fast incremental saves preserve object identities and page geometry: skip
                // `document_changed` so rendered page textures and text layers stay warm.
                if needs_view_refresh
                    && let Some(doc) = self.session.get(id)
                    && let Some(view) = self.asking_tab(id).and_then(|i| self.views.get_mut(i))
                {
                    view.document_changed(ctx, &doc.info);
                }
                // Saving over a version that changed on disk keeps this one: nothing to ask.
                for view in self.views.iter_mut().filter(|v| v.id == id) {
                    view.disk_changed = false;
                    view.redactions_applied = 0;
                    view.redactions_undone_after_save = 0;
                    view.saved_redactions_cut_off = false;
                }
                if !to_page {
                    let short = short_name(&in_flight.dest);
                    self.notify_fmt("Saved {name}", &[("name", &short)]);
                }
                #[cfg(target_os = "macos")]
                crate::macos_association::repair(&in_flight.dest);
                true
            }
            Err(e) => {
                self.notify_fmt("Saved, but reopening failed: {e}", &[("e", &e.to_string())]);
                false
            }
        }
    }

    /// The Lock signatures dialog answered (#2149): lock the document's Fill & Sign marks into
    /// its pages first when `lock`, then save as was asked. With `remember`, the answer becomes
    /// the preference (flatten on every save, or never ask again). Nothing changes when locking
    /// fails: the document still counts as holding a placed signature, so the next save asks
    /// again, and the answer isn't remembered. The placed-signature mark stays until the save
    /// succeeds, so a save that fails or is cancelled asks again too.
    pub(crate) fn answer_lock_signatures(&mut self, ctx: &egui::Context, lock: bool, remember: bool) {
        let Some(p) = self.pending_lock.take() else { return };
        if lock && !self.flatten_fill_sign_on_save && !self.flatten_fill_sign_in(ctx, p.id) {
            (p.failed)(self, ctx);
            return;
        }
        self.lock_answered = Some(p.id);
        if remember {
            if lock {
                self.flatten_fill_sign_on_save = true;
            } else {
                self.ask_to_lock_signatures = false;
            }
        }
        if let Some(index) = self.views.iter().position(|v| v.id == p.id) {
            self.save_then(ctx, index, p.target, p.after, p.failed);
        } else {
            (p.failed)(self, ctx);
        }
    }

    /// Lock now, on the notice shown after a signature is placed (#2149): lock document `id`'s
    /// Fill & Sign marks into its pages, as the save-time question's Lock does but without
    /// saving. Undoable. The next save doesn't ask, as no Fill & Sign mark is left to lock; the
    /// placed-signature mark itself stays, so undoing the lock brings back both the notice and the
    /// save-time question. Never on a digitally signed document.
    pub(crate) fn lock_signatures_now(&mut self, ctx: &egui::Context, id: DocId) {
        if self.session.get(id).is_none_or(|d| d.is_signed()) {
            return;
        }
        if self.flatten_fill_sign_in(ctx, id) {
            self.notify_tr("Signature locked into the page.");
        }
    }

    /// Lock document `id`'s Fill & Sign marks into its pages (an undoable edit). Returns false,
    /// having told the user why, when that fails.
    fn flatten_fill_sign_in(&mut self, ctx: &egui::Context, id: DocId) -> bool {
        let before = self.session.get(id).map(|d| d.edit_generation());
        if let Err(e) = self.session.apply(id, pdfcraft_engine::Edit::FlattenFillSign) {
            self.notify_error(e);
            return false;
        }
        if before != self.session.get(id).map(|d| d.edit_generation())
            && let Some(doc) = self.session.get(id)
            && let Some(view) = self.views.iter_mut().find(|v| v.id == id)
        {
            view.document_changed(ctx, &doc.info);
            // The marks left the comments: a selected one is gone, and its (page, index) could
            // now name another comment.
            view.session.comments.clear_selection();
        }
        true
    }

    /// Write document `id` to `dest` through the host's file service and, unless the target is
    /// the document's own file kept as it is, make `dest` the document's file. Returns `true` if
    /// written. Hands the bytes to the page or the browser's downloads on the web.
    #[cfg(target_arch = "wasm32")]
    fn save_doc_to(&mut self, ctx: &egui::Context, id: DocId, dest: &Path, target: SaveTarget) -> bool {
        let dest_text = dest.to_string_lossy().into_owned();
        let Some((_, bytes)) = self.document_bytes(ctx, id, target, Some(&dest_text)) else { return false };
        let Some(snapshot) = self.delivery_snapshot(id, bytes.clone()) else { return false };
        let intent = if target == SaveTarget::InPlace { WriteIntent::Save } else { WriteIntent::SaveAs };
        let to_page = match self.host.files().write(dest, &bytes, intent) {
            Ok(to_page) => to_page,
            Err(e) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", &dest_text), ("e", &e.to_string())]);
                return false;
            }
        };
        let saved = self.finish_delivery(ctx, snapshot, Some(dest_text));
        if !saved {
            return false;
        }
        // A page that took the bytes reports where they went itself; the browser's downloads say
        // nothing, so the notice does.
        if !to_page {
            let short = short_name(dest);
            self.notify_fmt("Downloaded {name}", &[("name", &short)]);
        }
        true
    }

    /// The bytes a save of document `id` writes, with the document's name; `None` (with a notice
    /// when something failed) when nothing should be written. Commits what is typed and runs the
    /// document's Will Save actions first. `dest` is the file being written, when known.
    #[cfg(any(target_arch = "wasm32", test))]
    fn document_bytes(&mut self, ctx: &egui::Context, id: DocId, target: SaveTarget, dest: Option<&str>) -> Option<(String, Arc<Vec<u8>>)> {
        // Save As answers on a later pass: commit what was typed meanwhile, too (#166), even if
        // another tab is active by then.
        self.session.ensure_scan_complete(id);
        if !self.commit_typing_in(ctx, id) || !self.flatten_fill_sign_for_save(ctx, id) {
            return None;
        }
        let recovered = self.recovered_paths.contains(&id);
        let Some((name, full)) = self.session.get(id).map(|d| {
            // Save As to another file and a recovered document are clean copies, without earlier
            // revisions that may retain deleted pages or replaced text (#2165, #3923). A signed
            // document stays incremental so its signatures keep covering the file.
            let full = (target != SaveTarget::InPlace || recovered)
                && !d.path.as_deref().is_some_and(|p| dest.is_some_and(|dest| crate::same_file(p, dest)))
                && d.read_only_reason.is_none()
                && !d.is_signed();
            (d.name.clone(), full)
        }) else {
            self.notify_tr("The document was closed before it could be saved.");
            return None;
        };
        self.run_document_actions(ctx, id, pdfcraft_engine::js::DocumentScriptEvent::WillSave);
        let bytes = if full { self.session.save_full_bytes(id) } else { self.session.save_bytes(id) };
        match bytes.and_then(|b| self.session.check_save(id, &b).map(|()| b)) {
            Ok(b) => Some((name, b)),
            Err(e) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                None
            }
        }
    }

    #[cfg(any(target_arch = "wasm32", test))]
    fn delivery_snapshot(&self, id: DocId, bytes: Arc<Vec<u8>>) -> Option<DeliverySnapshot> {
        let doc = self.session.get(id)?;
        Some(DeliverySnapshot {
            id,
            generation: doc.content_generation(),
            reload_generation: doc.reload_generation(),
            base: doc.saved_bytes(),
            bytes,
            redactions: self.views.iter().find(|view| view.id == id).map_or(0, |view| view.redactions_applied),
            redaction_lineage: doc.redaction_lineage(),
        })
    }

    /// Do not rebase a newer edit or reloaded document on an older delivered snapshot.
    #[cfg(any(target_arch = "wasm32", test))]
    fn finish_delivery(&mut self, ctx: &egui::Context, snapshot: DeliverySnapshot, path: Option<String>) -> bool {
        let Some(doc) = self.session.get(snapshot.id) else { return false };
        // A form or text draft can change after the byte snapshot without bumping the engine
        // generation yet. It must not be hidden by a successful completion or close callback.
        let pending_typing = self.views.iter().enumerate().any(|(i, view)| view.id == snapshot.id && self.has_unsaved_typing(i));
        if pending_typing
            || doc.content_generation() != snapshot.generation
            || doc.reload_generation() != snapshot.reload_generation
            || !Arc::ptr_eq(&doc.saved_bytes(), &snapshot.base)
        {
            if doc.reload_generation() == snapshot.reload_generation && Arc::ptr_eq(&doc.saved_bytes(), &snapshot.base) {
                for view in self.views.iter_mut().filter(|view| view.id == snapshot.id) {
                    // The older download is real even though newer edits must stay dirty. Record
                    // what it delivered so a later Undo cannot silently restore redacted content.
                    view.redactions_downloaded = snapshot.redactions;
                    view.redactions_delivered_lineage = snapshot.redaction_lineage.clone();
                }
            }
            self.notify_tr("An earlier version was saved.");
            return false;
        }
        if !self.finish_save(ctx, snapshot.id, snapshot.bytes, path) {
            return false;
        }
        for view in self.views.iter_mut().filter(|view| view.id == snapshot.id) {
            view.redactions_applied = snapshot.redactions;
            view.redactions_downloaded = snapshot.redactions;
            view.redactions_delivered_lineage = snapshot.redaction_lineage.clone();
        }
        true
    }

    /// The document `id` was written as `bytes`: it is saved now, under `path` when it takes a new
    /// file. Returns `true` unless reopening the written bytes failed.
    #[cfg(any(target_arch = "wasm32", test))]
    fn finish_save(&mut self, ctx: &egui::Context, id: DocId, bytes: Arc<Vec<u8>>, path: Option<String>) -> bool {
        match self.session.mark_saved(id, bytes, path) {
            Ok(()) => {
                self.forget_recovery(id);
                self.placed_signatures.remove(&id);
                // The tab in use: `sync_views` brings any other tab of the document up to date.
                if let Some(doc) = self.session.get(id)
                    && let Some(view) = self.asking_tab(id).and_then(|i| self.views.get_mut(i))
                {
                    view.document_changed(ctx, &doc.info);
                }
                // Saving over a version that changed on disk keeps this one: nothing to ask.
                for view in self.views.iter_mut().filter(|v| v.id == id) {
                    view.disk_changed = false;
                    view.redactions_applied = 0;
                    view.redactions_undone_after_save = 0;
                    view.saved_redactions_cut_off = false;
                }
                true
            }
            Err(e) => {
                self.notify_fmt("Saved, but reopening failed: {e}", &[("e", &e.to_string())]);
                false
            }
        }
    }
}

/// Whether `view` holds content that a saved or delivered Apply redactions removed: a saved step
/// is undone, cannot be redone, fewer steps are in effect than were delivered, or the document's
/// redaction lineage does not start with the delivered one (or the document is missing).
fn restores_saved_redactions(view: &crate::DocView, doc: Option<&pdfcraft_engine::Document>) -> bool {
    view.redactions_undone_after_save > 0
        || view.saved_redactions_cut_off
        || view.redactions_applied < view.redactions_downloaded
        || doc.is_none_or(|d| !d.redaction_lineage().starts_with(&view.redactions_delivered_lineage))
}

/// `name` without the `_Redacted` that [`pdfcraft_engine::redacted_file_name`] adds before the
/// extension ("contract_Redacted.pdf" gives "contract.pdf"). Any other name is returned as it is.
pub(crate) fn unredacted_file_name(name: &str) -> String {
    let cut = name.len().saturating_sub(4);
    let (stem, ext) = match (name.get(..cut), name.get(cut..)) {
        (Some(stem), Some(ext)) if ext.eq_ignore_ascii_case(".pdf") => (stem, ext),
        _ => (name, ""),
    };
    match stem.strip_suffix("_Redacted") {
        Some(base) if !base.is_empty() => format!("{base}{ext}"),
        _ => name.to_string(),
    }
}

/// The file name of `path`, for the notice after a save.
fn short_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod delivery_tests {
    use super::*;

    fn app() -> PdfCraftApp {
        let mut app = PdfCraftApp::for_unit_tests();
        app.open_bytes(&egui::Context::default(), "source.pdf", None, include_bytes!("../../tests/data/form.pdf").to_vec()).unwrap();
        app
    }

    fn apply_redaction(app: &mut PdfCraftApp, ctx: &egui::Context) {
        use pdfcraft_engine::{NewAnnotation, Shape, Style, rect_quad};
        let previous = app.views[0].redactions_applied;
        let shape = Shape::Redact { quads: vec![rect_quad([10.0, 140.0, 90.0, 180.0])], overlay: String::new(), look: Default::default() };
        let mark = NewAnnotation { page: 0, style: Style::default_for(&shape), shape, contents: String::new(), author: String::new() };
        assert!(app.apply_edit(ctx, pdfcraft_engine::Edit::AddAnnotation(mark)));
        assert!(app.apply_edit(ctx, pdfcraft_engine::Edit::ApplyRedactions { pages: None }));
        assert_eq!(app.views[0].redactions_applied, previous + 1);
    }

    #[test]
    fn batch_redaction_delivery_tracks_undo_redo_and_rebranch() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        use pdfcraft_engine::{Edit, NewAnnotation, Shape, Style, rect_quad};
        let shape = Shape::Redact { quads: vec![rect_quad([10.0, 140.0, 90.0, 180.0])], overlay: String::new(), look: Default::default() };
        let mark = NewAnnotation { page: 0, style: Style::default_for(&shape), shape, contents: String::new(), author: String::new() };
        assert!(app.apply_edit(&ctx, Edit::AddAnnotation(mark)));
        let batch = || Edit::Batch { label: "Batch redaction".into(), edits: vec![Edit::ApplyRedactions { pages: None }] };
        assert!(app.apply_edit(&ctx, batch()));
        assert_eq!(app.views[0].redactions_applied, 1);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        assert!(app.finish_delivery(&ctx, snapshot, None));
        app.undo(&ctx);
        assert_eq!(app.views[0].redactions_applied, 0);
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        // Even stale UI counters cannot bypass the engine lineage guard.
        app.views[0].redactions_applied = 1;
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        app.views[0].redactions_applied = 0;
        app.redo(&ctx);
        assert_eq!(app.views[0].redactions_applied, 1);
        assert!(!super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        app.undo(&ctx);
        assert!(app.apply_edit(&ctx, batch()));
        assert_eq!(app.views[0].redactions_applied, 1);
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
    }

    #[test]
    fn host_delivery_records_redactions_but_copy_does_not() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        app.host_save = Some(Box::new(|_, _, _| Ok(())));
        apply_redaction(&mut app, &ctx);
        assert_eq!(app.save_to_host(&ctx, id, "copy.pdf", SaveTarget::Copy), Some(true));
        assert_eq!(app.views[0].redactions_downloaded, 0);
        assert_eq!(app.save_to_host(&ctx, id, "source.pdf", SaveTarget::InPlace), Some(true));
        assert_eq!(app.views[0].redactions_downloaded, 1);
        assert_eq!(app.views[0].redactions_delivered_lineage, app.session.get(id).unwrap().redaction_lineage());
        app.undo(&ctx);
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
    }

    #[test]
    fn delivered_snapshot_keeps_redaction_count() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let bytes = app.session.save_bytes(id).unwrap();
        let snapshot = app.delivery_snapshot(id, bytes).unwrap();
        assert!(app.finish_delivery(&ctx, snapshot, None));
        assert_eq!((app.views[0].redactions_applied, app.views[0].redactions_downloaded), (1, 1));
    }

    #[test]
    fn delayed_delivery_does_not_discard_newer_edits() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let bytes = app.session.save_bytes(id).unwrap();
        let snapshot = app.delivery_snapshot(id, bytes).unwrap();
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        let generation = app.session.get(id).unwrap().edit_generation();
        let undo = app.session.get(id).unwrap().can_undo().map(str::to_owned);
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        let doc = app.session.get(id).unwrap();
        assert_eq!(doc.edit_generation(), generation);
        assert!(doc.dirty);
        assert_eq!(doc.can_undo(), undo.as_deref());
        assert_eq!(app.views[0].redactions_downloaded, 1, "the older download did deliver this redaction");
        assert!(!app.views[0].saved_redactions_cut_off, "an unrelated edit did not undo the delivered redaction");
        app.undo(&ctx); // the rotation
        app.undo(&ctx); // the delivered redaction
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)), "undoing the delivered redaction must be noticed");
    }

    #[test]
    fn delayed_delivery_cannot_discard_a_queued_view_edit() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        let generation = app.session.get(id).unwrap().edit_generation();
        app.views[0].session.pending_edit = Some(pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 });
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert_eq!(app.session.get(id).unwrap().edit_generation(), generation);
        assert!(app.views[0].session.pending_edit.is_some());
        assert_eq!(app.views[0].redactions_downloaded, 1);
    }

    #[test]
    fn delayed_delivery_before_another_redaction_keeps_both_histories_distinct() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        apply_redaction(&mut app, &ctx);
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert_eq!((app.views[0].redactions_applied, app.views[0].redactions_downloaded), (2, 1));
        assert!(!app.views[0].saved_redactions_cut_off, "adding a redaction did not undo the delivered one");
        assert!(app.session.get(id).unwrap().dirty);
    }

    #[test]
    fn delayed_delivery_after_undo_preserves_redaction_cutoff() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        app.undo(&ctx);
        assert_eq!(app.views[0].redactions_applied, 0);
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        assert_eq!(app.views[0].redactions_downloaded, 1);
    }

    #[test]
    fn redo_after_delayed_delivery_restores_the_delivered_redaction() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        let delivered = snapshot.redaction_lineage.clone();
        app.undo(&ctx);
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        app.redo(&ctx);
        assert_eq!(app.session.get(id).unwrap().redaction_lineage(), delivered);
        assert!(!super::restores_saved_redactions(&app.views[0], app.session.get(id)));
    }

    #[test]
    fn undo_then_redo_of_delivered_redaction_keeps_its_identity() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        let lineage = snapshot.redaction_lineage.clone();
        app.undo(&ctx);
        app.redo(&ctx);
        assert_eq!(app.views[0].redactions_applied, 1);
        assert_eq!(app.session.get(id).unwrap().redaction_lineage(), lineage, "redo restored the original identity");
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(!super::restores_saved_redactions(&app.views[0], app.session.get(id)), "redo restored the exact delivered step");
    }

    #[test]
    fn undo_then_different_redaction_does_not_replace_the_delivered_one() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        let lineage = snapshot.redaction_lineage.clone();
        app.undo(&ctx);
        apply_redaction(&mut app, &ctx);
        assert_eq!(app.views[0].redactions_applied, 1);
        assert_ne!(app.session.get(id).unwrap().redaction_lineage(), lineage, "the replacement has a new identity");
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(super::restores_saved_redactions(&app.views[0], app.session.get(id)), "a different step did not restore the delivered redaction");
    }

    #[test]
    fn delayed_delivery_keeps_a_queued_edit_in_the_other_split_pane() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        app.split_tab(&ctx, 0, false);
        assert_eq!(app.views.len(), 2);
        assert_eq!(app.views[1].id, id);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        app.views[1].session.pending_edit = Some(pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 });
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(app.views[1].session.pending_edit.is_some());
        assert!(app.views.iter().all(|view| view.redactions_downloaded == 1));
    }

    #[test]
    fn revert_after_a_current_redacted_delivery_keeps_that_saved_lineage() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        assert!(app.finish_delivery(&ctx, snapshot, None));
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        app.revert_active(&ctx);
        assert!(!super::restores_saved_redactions(&app.views[0], app.session.get(id)), "the saved base still has the delivered redaction");
        assert_eq!(app.views[0].redactions_downloaded, 1);
    }

    #[test]
    fn revert_after_a_stale_redacted_delivery_restores_the_older_saved_base() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert!(!super::restores_saved_redactions(&app.views[0], app.session.get(id)));
        app.revert_active(&ctx);
        assert!(
            super::restores_saved_redactions(&app.views[0], app.session.get(id)),
            "the older saved base does not contain the delivered redaction"
        );
    }

    #[test]
    fn delivery_from_before_reload_cannot_modify_the_replacement() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let base = app.session.get(id).unwrap().saved_bytes();
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        app.session.reload(id, base).unwrap();
        app.views[0].saved_redactions_cut_off = false;
        let generation = app.session.get(id).unwrap().edit_generation();
        assert!(!app.finish_delivery(&ctx, snapshot, None));
        assert_eq!(app.session.get(id).unwrap().edit_generation(), generation);
        assert!(!app.views[0].saved_redactions_cut_off);
        assert_eq!(app.views[0].redactions_downloaded, 0, "the older delivery must not record its redactions in the replacement");
        assert!(app.views[0].redactions_delivered_lineage.is_empty(), "the older delivery must not record its lineage in the replacement");
    }

    #[test]
    fn a_display_change_during_delivery_does_not_make_it_stale() {
        let mut app = app();
        let ctx = egui::Context::default();
        let id = app.views[0].id;
        apply_redaction(&mut app, &ctx);
        let snapshot = app.delivery_snapshot(id, app.session.save_bytes(id).unwrap()).unwrap();
        assert!(app.session.set_hide_comments(id, true));
        assert!(app.finish_delivery(&ctx, snapshot, None));
        assert!(!app.session.get(id).unwrap().dirty);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod async_save_tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use craft::host::{AppInfo, Host, ManualJobs, ScriptedFiles, Wake};

    use super::{PdfCraftApp, SaveTarget};

    fn async_app(files: Arc<ScriptedFiles>) -> (PdfCraftApp, Arc<ManualJobs>) {
        let jobs = Arc::new(ManualJobs::new());
        let info = AppInfo { id: "pdfcraft", name: "PdfCraft", version: env!("CARGO_PKG_VERSION") };
        let host = Host::builder(info).jobs(jobs.clone()).files(files).build();
        let wake = Wake::none();
        let clipboard = craft::platform::clipboard::Clipboard::new(craft::platform::clipboard::SystemClipboard::new());
        let (intake, _) = craft::platform::open::FileIntake::new(wake.clone());
        let watch = craft::platform::watch::FileWatch::new(wake.clone()).inline();
        let services = crate::AppServices::new(wake, clipboard, None, None, intake, watch);
        let mut app = PdfCraftApp::with_host(Arc::new(host), services);
        app.async_saves = true;
        (app, jobs)
    }

    #[test]
    fn async_save_does_not_block_and_commits_on_poll() {
        let path = PathBuf::from("/pdfcraft-async-save/doc.pdf");
        let files = Arc::new(ScriptedFiles::new());
        let (mut app, jobs) = async_app(files.clone());
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "doc.pdf", Some(path.to_string_lossy().into_owned()), include_bytes!("../../tests/data/form.pdf").to_vec()).unwrap();
        let id = app.views[0].id;
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));

        let after_ran = Arc::new(AtomicBool::new(false));
        let failed_ran = Arc::new(AtomicBool::new(false));
        let after_flag = Arc::clone(&after_ran);
        let failed_flag = Arc::clone(&failed_ran);
        let started_sync = app.save_then(
            &ctx,
            0,
            SaveTarget::InPlace,
            move |_, _| after_flag.store(true, Ordering::SeqCst),
            move |_, _| failed_flag.store(true, Ordering::SeqCst),
        );
        assert!(!started_sync, "async save returns immediately without blocking the UI thread");
        assert!(app.in_flight_save.is_some());
        assert!(app.save_flow.is_busy());
        assert!(files.file(&path).is_none(), "background write has not run yet");
        assert!(app.session.get(id).unwrap().dirty);
        assert!(!after_ran.load(Ordering::SeqCst));

        // A second save started while the first is writing is rejected as busy without losing the first.
        assert!(!app.save_active(&ctx, SaveTarget::InPlace));
        assert!(app.in_flight_save.is_some());

        jobs.run_all();
        assert!(app.poll_save_jobs(&ctx), "polling drains and commits the completed save");
        assert!(app.in_flight_save.is_none());
        assert!(!app.save_flow.is_busy());
        assert!(files.file(&path).is_some_and(|b| b.starts_with(b"%PDF")));
        assert!(!app.session.get(id).unwrap().dirty);
        assert!(after_ran.load(Ordering::SeqCst));
        assert!(!failed_ran.load(Ordering::SeqCst));
    }

    #[test]
    fn async_save_with_concurrent_edit_stays_dirty_and_runs_failed() {
        let path = PathBuf::from("/pdfcraft-async-save/stale.pdf");
        let files = Arc::new(ScriptedFiles::new());
        let (mut app, jobs) = async_app(files.clone());
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "stale.pdf", Some(path.to_string_lossy().into_owned()), include_bytes!("../../tests/data/form.pdf").to_vec()).unwrap();
        let id = app.views[0].id;
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));

        let after_ran = Arc::new(AtomicBool::new(false));
        let failed_ran = Arc::new(AtomicBool::new(false));
        let after_flag = Arc::clone(&after_ran);
        let failed_flag = Arc::clone(&failed_ran);
        assert!(!app.save_then(
            &ctx,
            0,
            SaveTarget::InPlace,
            move |_, _| after_flag.store(true, Ordering::SeqCst),
            move |_, _| failed_flag.store(true, Ordering::SeqCst),
        ));
        // Edit the document while the save is still running in the background.
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));

        jobs.run_all();
        assert!(!app.poll_save_jobs(&ctx), "a stale background save does not overwrite newer edits");
        assert!(app.in_flight_save.is_none());
        assert!(!app.save_flow.is_busy());
        assert!(files.file(&path).is_some(), "the earlier snapshot reached disk");
        assert!(app.session.get(id).unwrap().dirty, "newer edits remain dirty");
        assert!(!after_ran.load(Ordering::SeqCst));
        assert!(failed_ran.load(Ordering::SeqCst));
    }

    #[test]
    fn async_save_write_failure_releases_flow_and_runs_failed() {
        let path = PathBuf::from("/pdfcraft-async-save/refused.pdf");
        let files = Arc::new(ScriptedFiles::new().failing_writes(&path));
        let (mut app, jobs) = async_app(files);
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "refused.pdf", Some(path.to_string_lossy().into_owned()), include_bytes!("../../tests/data/form.pdf").to_vec()).unwrap();
        let id = app.views[0].id;
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));

        let after_ran = Arc::new(AtomicBool::new(false));
        let failed_ran = Arc::new(AtomicBool::new(false));
        let after_flag = Arc::clone(&after_ran);
        let failed_flag = Arc::clone(&failed_ran);
        assert!(!app.save_then(
            &ctx,
            0,
            SaveTarget::InPlace,
            move |_, _| after_flag.store(true, Ordering::SeqCst),
            move |_, _| failed_flag.store(true, Ordering::SeqCst),
        ));

        jobs.run_all();
        assert!(!app.poll_save_jobs(&ctx));
        assert!(app.in_flight_save.is_none());
        assert!(!app.save_flow.is_busy());
        assert!(app.session.get(id).unwrap().dirty);
        assert!(!after_ran.load(Ordering::SeqCst));
        assert!(failed_ran.load(Ordering::SeqCst));
    }
}
