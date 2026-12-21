use std::sync::{OnceLock, PoisonError};

use super::{
    Arc, DocId, Document, EditError, EditImpact, Keys, OpenError, ParsedPdfHandle, RecoverySnapshot, RenderRuntime, SaveOptions, Session,
    SignOptions, StatusCaptions, TrustStore, check_reopens, display_bytes, editor_signatures, guard, writable, write_full, write_incremental,
    xfa_sync_datasets,
};

/// Detached snapshot of document state for executing a save (serialize + verify + reopen) on a
/// background worker thread without blocking the UI thread.
pub struct SaveJobInput {
    cos: Option<pdfcraft_cos::Document>,
    fallback_bytes: Arc<Vec<u8>>,
    saved_base: Arc<Vec<u8>>,
    keys: Keys,
    saved_keys: Keys,
    redaction_lineage: Arc<Vec<u64>>,
    render_password: Option<String>,
    expected_pages: usize,
    is_signed: bool,
    may_have_password_fields: bool,
    mod_date: Option<String>,
    full: bool,
    content_generation: u64,
    reload_generation: u64,
}

/// Verified result of [`Session::execute_save_job`], ready to be written to disk and committed
/// via [`Session::commit_saved`] without a second COS parse.
pub struct PreparedSave {
    pub bytes: Arc<Vec<u8>>,
    pub preserves_objects: bool,
    pub content_generation: u64,
    pub reload_generation: u64,
    pub(crate) reopened_cos: Option<pdfcraft_cos::Document>,
    pub(crate) saved_keys: Vec<u32>,
    pub(crate) saved_base: Arc<Vec<u8>>,
    pub(crate) keys: Keys,
    pub(crate) redaction_lineage: Arc<Vec<u64>>,
}

/// Detached snapshot of document state for building a [`RecoverySnapshot`] off the UI thread.
pub struct RecoveryJobInput {
    doc: DocId,
    name: String,
    path: Option<String>,
    cos: Option<pdfcraft_cos::Document>,
    already_materialized: Option<Arc<Vec<u8>>>,
    fallback_bytes: Arc<Vec<u8>>,
    encrypted: bool,
}

impl Session {
    /// The bytes to write for Save: an incremental update of the file as opened/last saved,
    /// with `/ModDate` stamped. Call `mark_saved` after writing them successfully.
    ///
    /// A file whose cross-reference data had to be rebuilt is written in full even when nothing
    /// was edited: its bytes as opened are the damaged file, and this save is how the repair the
    /// user was told about reaches the disk (#1937). Not a signed one: a full rewrite would
    /// break its signatures, so with no edits it keeps its bytes, damage and all.
    pub fn save_bytes(&self, id: DocId) -> Result<Arc<Vec<u8>>, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let Some(editor) = doc.editor.as_ref() else { return Ok(doc.working_bytes()) };
        let on_saved = Arc::ptr_eq(editor.cos.bytes(), &editor.saved);
        if !editor.cos.is_modified() && on_saved && (!editor.cos.reconstructed() || doc.is_signed()) {
            return Ok(editor.saved.clone());
        }
        // What the user removed again before saving (a cleared redaction mark) stays out of the file.
        let opts = SaveOptions { mod_date: self.now().map(pdfcraft_cos::pdf_date), drop_unlinked: true, ..SaveOptions::default() };
        // A restored snapshot can be based on an earlier revision. Append to the last saved
        // file so that revision stays in the chain. A full rewrite (redaction, new encryption,
        // a reconstructed file) still writes the current graph on its own.
        let rewrite = editor.cos.full_save_required() || editor.cos.encryption_changed() || editor.cos.revisions().is_empty();
        let cos = if doc_may_have_password_fields(doc) { writable(&editor.cos)? } else { std::borrow::Cow::Borrowed(&editor.cos) };
        guard(|| {
            if on_saved || rewrite {
                write_incremental(&cos, &opts)
            } else {
                let mut base = pdfcraft_cos::Document::open_with_password(editor.saved.clone(), editor.saved_keys.reopen.as_deref())?;
                base.overlay_changes_from(&cos)?;
                write_incremental(&base, &opts)
            }
        })
        .map_err(EditError::Write)?
        .map(Arc::new)
        .map_err(|e| EditError::Write(e.to_string()))
    }

    /// Capture a cheap (<1 ms) CoW snapshot of document `id` for off-thread saving via
    /// [`Session::execute_save_job`] and [`Session::commit_saved`].
    pub fn prepare_save_job(&self, id: DocId, full: bool) -> Result<SaveJobInput, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        if full {
            if is_signed_for_full_save(doc) {
                return Err(EditError::Signed);
            }
            if doc.editor.is_none() {
                return Err(EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()));
            }
        }
        let mod_date = self.now().map(pdfcraft_cos::pdf_date);
        let (cos, fallback_bytes, saved_base, keys, saved_keys, redaction_lineage) = match doc.editor.as_ref() {
            Some(editor) => (
                Some(editor.cos.clone()),
                Arc::new(Vec::new()),
                editor.saved.clone(),
                editor.keys.clone(),
                editor.saved_keys.clone(),
                editor.redaction_lineage.clone(),
            ),
            None => (None, doc.working_bytes(), doc.base_bytes.clone(), Keys::default(), Keys::default(), Arc::new(Vec::new())),
        };
        let is_signed = if full {
            false
        } else if doc.is_signed() {
            true
        } else if !doc.sig_timestamps_scanned && doc.editor.as_ref().is_some_and(|e| e.cos.reconstructed()) {
            is_signed_for_full_save(doc)
        } else {
            false
        };
        Ok(SaveJobInput {
            cos,
            fallback_bytes,
            saved_base,
            keys,
            saved_keys,
            redaction_lineage,
            render_password: doc.password.clone(),
            expected_pages: doc.info.pages.len(),
            is_signed,
            may_have_password_fields: doc_may_have_password_fields(doc),
            mod_date,
            full,
            content_generation: doc.content_generation,
            reload_generation: doc.reload_generation,
        })
    }

    /// Serialize, reopen once, and verify page count on a background worker thread.
    pub fn execute_save_job(input: SaveJobInput) -> Result<PreparedSave, EditError> {
        let Some(ref cos) = input.cos else {
            return Ok(PreparedSave {
                bytes: input.fallback_bytes,
                preserves_objects: true,
                content_generation: input.content_generation,
                reload_generation: input.reload_generation,
                reopened_cos: None,
                saved_keys: Vec::new(),
                saved_base: input.saved_base,
                keys: input.keys,
                redaction_lineage: input.redaction_lineage,
            });
        };
        let saved_keys = cos.modified_object_numbers();
        let bytes = serialize_save_input(cos, &input)?;
        let preserves_objects = !input.full && bytes.starts_with(cos.bytes().as_slice()) && bytes.starts_with(input.saved_base.as_slice());
        let reopened =
            pdfcraft_cos::Document::open_with_password(bytes.clone(), input.keys.reopen.as_deref()).map_err(|e| EditError::Reopen(e.to_string()))?;
        pdfcraft_render::check_pages(bytes.clone(), input.render_password.as_deref(), input.expected_pages)
            .map_err(|e| EditError::Reopen(e.to_string()))?;
        Ok(PreparedSave {
            bytes,
            preserves_objects,
            content_generation: input.content_generation,
            reload_generation: input.reload_generation,
            reopened_cos: Some(reopened),
            saved_keys,
            saved_base: input.saved_base,
            keys: input.keys,
            redaction_lineage: input.redaction_lineage,
        })
    }

    /// Commit a [`PreparedSave`] after its bytes have been written to disk. Returns
    /// `Ok(needs_view_refresh)` (`false` on the fast incremental save path and when concurrent
    /// edits arrived while saving).
    pub fn commit_saved(&mut self, id: DocId, prepared: PreparedSave, path: Option<String>) -> Result<bool, EditError> {
        self.ensure_scan_complete(id);
        let (doc, runtime) = self.doc_and_runtime_mut(id)?;
        if doc.reload_generation != prepared.reload_generation {
            return Err(EditError::Invalid("the document was reloaded while saving".into()));
        }
        if doc.content_generation != prepared.content_generation {
            apply_saved_path(doc, path);
            if let Some(editor) = doc.editor.as_mut()
                && Arc::ptr_eq(&editor.saved, &prepared.saved_base)
            {
                if prepared.preserves_objects
                    && let Some(reopened) = prepared.reopened_cos.as_ref()
                {
                    rebase_history_onto(&mut editor.undo, &mut editor.redo, reopened, &prepared.keys, &prepared.saved_keys);
                }
                editor.file = prepared.bytes.clone();
                editor.saved = prepared.bytes;
                editor.saved_redaction_lineage = prepared.redaction_lineage;
                editor.saved_keys = prepared.keys;
                editor.unsaved_file = false;
                editor.as_opened = None;
            }
            doc.dirty = true;
            doc.generation += 1;
            doc.record_impact(EditImpact::none());
            return Ok(false);
        }
        Self::commit_rebased_save(runtime, doc, prepared.bytes, prepared.reopened_cos, prepared.preserves_objects, path)
    }

    /// A compact, garbage-collected rewrite (Save As ▸ "Optimized" / Reduce File Size groundwork).
    pub fn save_full_bytes(&self, id: DocId) -> Result<Arc<Vec<u8>>, EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        if is_signed_for_full_save(doc) {
            return Err(EditError::Signed);
        }
        let editor = doc.editor.as_ref().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        let opts = SaveOptions { mod_date: self.now().map(pdfcraft_cos::pdf_date), ..SaveOptions::default() };
        let cos = writable(&editor.cos)?;
        guard(|| write_full(&cos, &opts)).map_err(EditError::Write)?.map(Arc::new).map_err(|e| EditError::Write(e.to_string()))
    }

    /// Check that `bytes`, from [`Self::save_bytes`] or [`Self::save_full_bytes`], reopen as this
    /// document before they are written (#1698): [`Self::mark_saved`] only finds out after the
    /// file has been replaced. Same error as `mark_saved`.
    pub fn check_save(&self, id: DocId, bytes: &Arc<Vec<u8>>) -> Result<(), EditError> {
        let doc = self.get(id).ok_or(EditError::NoDocument)?;
        let Some(editor) = doc.editor.as_ref() else { return Ok(()) };
        check_reopens(bytes, editor.keys.reopen.as_deref(), doc.password.as_deref(), Some(doc.info.pages.len()))
    }

    /// Record a successful save of `bytes` (to `path`, if any): rebase editing on the saved file
    /// so the next save appends only newer edits. Undo history is kept.
    pub fn mark_saved(&mut self, id: DocId, bytes: Arc<Vec<u8>>, path: Option<String>) -> Result<(), EditError> {
        self.ensure_scan_complete(id);
        let (doc, runtime) = self.doc_and_runtime_mut(id)?;
        let preserves_objects =
            doc.editor.as_ref().is_none_or(|e| bytes.starts_with(e.cos.bytes().as_slice()) && bytes.starts_with(e.saved.as_slice()));
        Self::commit_rebased_save(runtime, doc, bytes, None, preserves_objects, path).map(|_| ())
    }

    fn commit_rebased_save(
        runtime: &RenderRuntime,
        doc: &mut Document,
        bytes: Arc<Vec<u8>>,
        reopened_cos: Option<pdfcraft_cos::Document>,
        preserves_objects: bool,
        path: Option<String>,
    ) -> Result<bool, EditError> {
        let mut renumbered = false;
        let mut typed_changed_xfa = false;
        let mut has_typed_passwords = false;
        let mut newly_signed = false;
        let check_passwords = doc_may_have_password_fields(doc);
        if let Some(editor) = doc.editor.as_mut() {
            // An encrypted file needs the password it is protected with now (the owner
            // password when known, so saving never downgrades this session's rights).
            let keys = editor.keys.clone();
            // The saved file carries no Password-field values (#3943, #3944); the open document keeps them.
            let typed = if check_passwords { pdfcraft_forms::password_values(&editor.cos) } else { Vec::new() };
            has_typed_passwords = !typed.is_empty();
            let reopened = match reopened_cos {
                Some(cos) => cos,
                None => {
                    pdfcraft_cos::Document::open_with_password(bytes.clone(), keys.reopen.as_deref()).map_err(|e| EditError::Reopen(e.to_string()))?
                }
            };
            if !bytes.starts_with(editor.saved.as_slice()) {
                renumbered = true;
                crate::js::replace_runtime(&mut doc.js_runtime);
            }
            let saved_keys = editor.cos.modified_object_numbers();
            newly_signed = doc.signatures.is_empty()
                && (!preserves_objects || incremental_save_may_have_new_signature(&reopened, &saved_keys))
                && pdfcraft_sign::has_signatures(&reopened);
            if preserves_objects {
                rebase_history_onto(&mut editor.undo, &mut editor.redo, &reopened, &keys, &saved_keys);
            }
            editor.cos = reopened;
            if has_typed_passwords {
                pdfcraft_forms::restore_password_values(&mut editor.cos, &typed).map_err(|e| EditError::Reopen(e.to_string()))?;
            }
            if has_typed_passwords && doc.info.xfa.is_some() {
                typed_changed_xfa = true;
                sync_saved_xfa_datasets(&mut editor.cos, doc.xfa_template.as_deref());
            }
            editor.file = bytes.clone();
            editor.saved = bytes.clone();
            editor.saved_redaction_lineage = editor.redaction_lineage.clone();
            editor.saved_keys = keys;
            editor.unsaved_file = false;
            // The saved file holds what opening appended: from now on it is the file.
            editor.as_opened = None;
        }
        apply_saved_path(doc, path);
        doc.dirty = false;
        doc.generation += 1;
        if preserves_objects && !typed_changed_xfa && doc.signatures.is_empty() && !newly_signed {
            apply_incremental_save_fast_path(runtime, doc, bytes, has_typed_passwords);
            if let Some(editor) = doc.editor.as_ref() {
                editor.cos.clear_caches();
            }
            return Ok(false);
        }
        let refreshed = if renumbered { Self::refresh_renumbered(runtime, doc) } else { Self::refresh(runtime, doc) };
        refreshed.inspect_err(|_| Self::show_released(runtime, doc))?;
        if let Some(editor) = doc.editor.as_ref() {
            editor.cos.clear_caches();
        }
        doc.record_impact(EditImpact::all());
        Ok(true)
    }

    /// Enter the permissions (owner) password of a document opened with its user password,
    /// lifting its restrictions for this session (Acrobat asks for it before changing security).
    /// Not an edit: nothing is marked unsaved and there is no undo step. Undo and redo states
    /// are unlocked as well, and saving keeps the rights. Unencrypted documents and documents
    /// opened by the owner need nothing.
    pub fn unlock(&mut self, id: DocId, password: &str) -> Result<(), EditError> {
        let doc = self.doc_mut(id)?;
        let editor = doc.editor.as_mut().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        if editor.cos.permissions().is_none_or(|p| p.owner) {
            return Ok(());
        }
        editor.cos.unlock(password).map_err(|e| match e {
            pdfcraft_cos::CosError::WrongPassword => EditError::WrongPassword,
            other => EditError::Protection(other.to_string()),
        })?;
        // Saving a state that keeps the security it was opened with reopens it with the same
        // passwords, so it reopens as owner.
        let reopen_as_owner = |cos: &pdfcraft_cos::Document, keys: &mut Keys| {
            if !cos.encryption_changed() {
                keys.reopen = Some(password.to_owned());
            }
        };
        reopen_as_owner(&editor.cos, &mut editor.keys);
        // Other states with the same restricted access are unlocked too; states opened with
        // other passwords (protection changed and saved since) stay as they are.
        for snap in editor.undo.iter_mut().chain(editor.redo.iter_mut()) {
            if snap.cos.permissions().is_some_and(|p| !p.owner) && snap.cos.unlock(password).is_ok() {
                reopen_as_owner(&snap.cos, &mut snap.keys);
            }
        }
        Ok(())
    }

    /// File ▸ Revert: back to the last saved version (or the file as opened). Undo history is
    /// cleared, as in Acrobat, and the document's opening scripts run again.
    pub fn revert(&mut self, id: DocId) -> Result<(), EditError> {
        self.invalidate_javascript(id);
        let (doc, runtime) = self.doc_and_runtime_mut(id)?;
        let editor = doc.editor.as_mut().ok_or_else(|| EditError::ReadOnly(doc.read_only_reason.clone().unwrap_or_default()))?;
        let base = editor.saved.clone();
        // The saved file opens with the passwords it was saved with. The current snapshot may
        // be an older revision (undo past that save), so its own base is not the saved file.
        let mut candidates = vec![editor.saved_keys.clone(), editor.keys.clone()];
        candidates.extend(editor.undo.iter().rev().map(|s| s.keys.clone()));
        candidates.push(Keys::default());
        let (cos, keys) = candidates
            .into_iter()
            .find_map(|k| pdfcraft_cos::Document::open_with_password(base.clone(), k.reopen.as_deref()).ok().map(|c| (c, k)))
            .ok_or_else(|| EditError::Reopen("the saved file can't be opened".into()))?;
        let shared_review = crate::shared_review::discover_review(&cos);
        let shared_review_sync = crate::shared_review::SyncTracker::from_document(&cos);
        editor.cos = cos;
        editor.keys = keys;
        editor.redaction_lineage = editor.saved_redaction_lineage.clone();
        editor.undo.clear();
        editor.redo.clear();
        editor.page_refs.clear();
        // Reverting discards pulled/local comments, so reset shared-review tracking to match the
        // saved bytes (avoiding stale `remote_mine` UUIDs that would delete server comments).
        doc.shared_review = shared_review;
        doc.shared_review_sync = shared_review_sync;
        doc.bump_review_sync_generation();
        Self::adopt_keys(doc);
        Self::sync_dirty(doc);
        // The changes whose exits ran are gone with the rest: skip no exit.
        doc.xfa_exited.clear();
        doc.generation += 1;
        doc.content_generation += 1;
        Self::refresh(runtime, doc).inspect_err(|_| Self::show_released(runtime, doc))?;
        doc.record_impact(EditImpact::all());
        // Reverting reopens the saved file, in a fresh realm: its opening scripts run again,
        // as they do on opening it (#269).
        self.run_open_scripts(id);
        Ok(())
    }

    /// The document's file changed on disk (a LaTeX or Typst build rewrote it, #431): open
    /// `bytes`, the file as it is now, in its place. Everything opening does runs again (XFA
    /// layout and scripts, signatures, repairs), but the document keeps its id, name and path,
    /// so its tab and view stay with it. Undo history goes, as with Revert. The password it was
    /// opened with is tried; on any failure the document is left as it was.
    pub fn reload(&mut self, id: DocId, bytes: Arc<Vec<u8>>) -> Result<(), OpenError> {
        let old = self.docs.iter().position(|d| d.id == id).ok_or_else(|| OpenError::Invalid("the document is not open".into()))?;
        let doc = &self.docs[old];
        // Opening the replacement can initialize a new worker. Wait for the old
        // invocation to finish before allowing repeated reloads of this document.
        #[cfg(not(target_arch = "wasm32"))]
        if doc.js_runtime.lock().map_err(|_| OpenError::Invalid("script runtime unavailable".into()))?.is_executing() {
            return Err(OpenError::Invalid("a script is still running in this document; retry the reload once it finishes".into()));
        }
        let (name, path, generation, content_generation, reload_generation, review_sync_generation) =
            (doc.name.clone(), doc.path.clone(), doc.generation, doc.content_generation, doc.reload_generation, doc.review_sync_generation);
        let password = doc.editor.as_ref().and_then(|e| e.keys.reopen.clone()).or_else(|| doc.password.clone());
        let new_id = self.open(name, path, bytes, password.as_deref())?;
        let at = self.docs.iter().position(|d| d.id == new_id).ok_or_else(|| OpenError::Invalid("the new version was not kept".into()))?;
        let mut doc = self.docs.remove(at);
        doc.id = id;
        // How the document is shown is the reader's, not the file's: reading colours, hidden
        // comments, and watermark visibility stay as they were (#3443).
        if let Some(old_doc) = self.docs.get(old)
            && (doc.config.reading_colors != old_doc.config.reading_colors
                || doc.config.hide_comments != old_doc.config.hide_comments
                || doc.config.hide_watermarks != old_doc.config.hide_watermarks)
        {
            doc.config.reading_colors = old_doc.config.reading_colors;
            doc.config.hide_comments = old_doc.config.hide_comments;
            doc.config.hide_watermarks = old_doc.config.hide_watermarks;
        }
        // Caches keyed by the edit generation (edit lines, images, measurements) must see a new one.
        doc.recent_impacts_base = generation;
        doc.generation = generation + 1;
        doc.content_generation = content_generation + 1;
        doc.reload_generation = reload_generation + 1;
        doc.review_sync_generation = review_sync_generation;
        doc.bump_review_sync_generation();
        doc.record_impact(EditImpact::all());
        // `open` pushed the new version last, so the old one is still at `old`.
        let slot = self.docs.get_mut(old).ok_or_else(|| OpenError::Invalid("the document is not open".into()))?;
        slot.evict_all_parsed(&self.render_runtime);
        *slot = doc;
        Ok(())
    }

    /// Every open document with its edit generation and whether it has unsaved changes: what the
    /// autosave timer decides from. The timer, not the session, tracks what was already written.
    pub fn autosave_docs(&self) -> impl Iterator<Item = (DocId, u64, bool)> + '_ {
        self.docs.iter().map(|d| (d.id, d.generation, d.dirty))
    }

    /// Capture a cheap CoW snapshot of document `id` for off-thread crash-recovery serialization
    /// ([`Session::execute_recovery_job`]). `None` for a clean or unknown document.
    pub fn prepare_recovery_job(&self, id: DocId) -> Option<RecoveryJobInput> {
        let d = self.get(id).filter(|d| d.dirty)?;
        let cos = d.editor.as_ref().map(|e| e.cos.clone());
        let already_materialized = d.materialized_bytes.get().cloned();
        let fallback_bytes = if cos.is_some() { d.base_bytes.clone() } else { d.working_bytes() };
        let encrypted = d.info.encrypted || d.editor.as_ref().is_some_and(|e| e.cos.security().is_some());
        Some(RecoveryJobInput { doc: d.id, name: d.name.clone(), path: d.path.clone(), cos, already_materialized, fallback_bytes, encrypted })
    }

    /// Serialize a [`RecoveryJobInput`] on a background thread, stripping Password-field values.
    pub fn execute_recovery_job(input: RecoveryJobInput) -> Option<RecoverySnapshot> {
        let bytes = match input.cos {
            Some(cos) => {
                if pdfcraft_forms::has_password_values(&cos) || pdfcraft_xfa::has_password_values(&cos) {
                    let clean = writable(&cos).ok()?;
                    Arc::new(write_incremental(&clean, &SaveOptions::default()).ok()?)
                } else if let Some(ready) = input.already_materialized {
                    ready
                } else if !cos.is_modified() {
                    cos.bytes().clone()
                } else {
                    Arc::new(write_incremental(&cos, &SaveOptions::default()).ok()?)
                }
            }
            None => input.fallback_bytes,
        };
        Some(RecoverySnapshot { doc: input.doc, name: input.name, path: input.path, bytes, encrypted: input.encrypted })
    }

    /// The recovery snapshot of document `id`: its current working file, encrypted documents
    /// staying encrypted. `None` for a clean or unknown document. Nothing is marked as written.
    pub fn recovery_snapshot(&self, id: DocId) -> Option<RecoverySnapshot> {
        Self::execute_recovery_job(self.prepare_recovery_job(id)?)
    }

    /// Mark a document opened from a recovery file: it has unsaved changes and belongs at
    /// `path` (where Save writes), as when the session ended.
    pub fn mark_recovered(&mut self, id: DocId, path: Option<String>) {
        if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
            d.path = path;
            d.dirty = true;
            if let Some(e) = d.editor.as_mut() {
                e.unsaved_file = true;
            }
            d.generation += 1;
            d.record_impact(EditImpact::none());
        }
    }

    /// The certificates trusted for signing.
    pub fn trusted_certificates(&self) -> &[pdfcraft_sign::Certificate] {
        &self.trust.certs
    }

    /// Change the trust store, revalidate every open document's signatures, and rebuild its
    /// display copy and renderer to match (working file untouched, generation/dirty unchanged:
    /// trust alone is not an edit). This happens once, however many changes `change` makes:
    /// revalidating runs chain building and signature verification for every signature, against
    /// every certificate of every trust list.
    pub fn update_trust(&mut self, change: impl FnOnce(&mut TrustStore)) {
        let mut trust = (*self.trust).clone();
        change(&mut trust);
        self.trust = Arc::new(trust);
        self.revalidate_signatures();
    }

    /// Replace the trusted certificates (see [`Session::update_trust`]).
    pub fn set_trusted_certificates(&mut self, certs: Vec<pdfcraft_sign::Certificate>) {
        self.update_trust(|trust| trust.certs = certs);
    }

    /// The trust lists the user loaded (e.g. the EU Trusted Lists' qualified CAs), none by default.
    /// They are not part of [`Session::trusted_certificates`].
    pub fn trust_lists(&self) -> &[pdfcraft_sign::trust::TrustList] {
        &self.trust.lists
    }

    /// Load `list` (replacing a list of the same name) and revalidate every open document.
    pub fn add_trust_list(&mut self, list: pdfcraft_sign::trust::TrustList) {
        self.update_trust(|trust| trust.add_list(list));
    }

    /// Remove the trust list called `name` and revalidate every open document.
    pub fn remove_trust_list(&mut self, name: &str) {
        self.update_trust(|trust| trust.remove_list(name));
    }

    fn revalidate_signatures(&mut self) {
        #[cfg(test)]
        {
            self.revalidations += 1;
        }
        for doc in &mut self.docs {
            Self::revalidate(&self.render_runtime, doc, self.trust.clone());
        }
    }

    /// Validate `doc`'s signatures against `trust`, and rebuild its display copy and parsed handle
    /// when the display bytes change: the verdicts choose what the copy draws. An unsigned document
    /// has nothing to validate and keeps both. Viewer caches are invalidated by the UI trust path.
    pub(crate) fn revalidate(runtime: &RenderRuntime, doc: &mut Document, trust: Arc<TrustStore>) {
        doc.trust = trust;
        if doc.signatures.is_empty() {
            return;
        }
        let bytes = doc.working_bytes();
        let prev_display = doc.display_bytes();
        let Some(editor) = doc.editor.as_mut() else { return };
        let mut signatures = editor_signatures(editor, &bytes, &doc.trust, &doc.sig_cache);
        let next_display = display_bytes(Some(editor), &bytes, &mut signatures, &doc.captions);
        let display_changed = !Arc::ptr_eq(&prev_display, &next_display);
        doc.signatures = Arc::new(signatures);
        if display_changed {
            let next_parsed = ParsedPdfHandle::deferred(next_display.clone(), doc.password.as_deref().map(Arc::from));
            doc.reset_all_caches_for_new_base(runtime, bytes, next_display, next_parsed);
        }
    }

    /// The words the caption of a named-layer signature appearance is drawn with
    /// ([`pdfcraft_sign::show_status_layers`]), in the interface language. When they change, every
    /// open document's display copy and parsed handle are rebuilt; like trust, this is not an edit.
    /// Returns whether they changed.
    pub fn set_signature_captions(&mut self, captions: StatusCaptions) -> bool {
        if *self.captions == captions {
            return false;
        }
        self.captions = Arc::new(captions);
        for doc in &mut self.docs {
            Self::draw_captions(&self.render_runtime, doc, self.captions.clone());
        }
        true
    }

    /// Draw `doc`'s signature status layers with `captions`: the display copy and parsed handle are
    /// rebuilt when it draws a signature's state (working file, generation and dirty unchanged).
    /// Whether a state is drawn does not depend on the words: a caption that can't be drawn in
    /// them is drawn in English.
    pub(crate) fn draw_captions(runtime: &RenderRuntime, doc: &mut Document, captions: Arc<StatusCaptions>) {
        doc.captions = captions;
        if !doc.signatures.iter().any(|s| s.verdict_shown) {
            return;
        }
        let bytes = doc.working_bytes();
        let prev_display = doc.display_bytes();
        let Some(editor) = doc.editor.as_mut() else { return };
        let signatures = Arc::make_mut(&mut doc.signatures);
        let next_display = display_bytes(Some(editor), &bytes, signatures, &doc.captions);
        let display_changed = !Arc::ptr_eq(&prev_display, &next_display);
        if display_changed {
            let next_parsed = ParsedPdfHandle::deferred(next_display.clone(), doc.password.as_deref().map(Arc::from));
            doc.reset_all_caches_for_new_base(runtime, bytes, next_display, next_parsed);
        }
    }

    /// The signing time as a PDF date in local time with its offset (`D:…+02'00'`).
    pub fn signing_date(&self) -> String {
        let offset = self.local_offset();
        let local = pdfcraft_cos::pdf_date(self.now().unwrap_or(0) + offset);
        let stamp = local.trim_end_matches('Z');
        if offset == 0 {
            return format!("{stamp}Z");
        }
        let (sign, m) = if offset < 0 { ('-', -offset / 60) } else { ('+', offset / 60) };
        format!("{stamp}{sign}{:02}'{:02}'", m / 60, m % 60)
    }

    /// The repaired-file refusal [`Session::sign`] makes, asked on its own so signing can be
    /// refused when it starts, before a digital ID, password and save path are chosen. A document
    /// that can't be edited passes here; signing it says why.
    pub fn check_signable(&self, doc: DocId) -> Result<(), EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        d.editor.as_ref().map_or(Ok(()), |editor| shows_what_is_signed(d, &editor.cos))
    }

    /// Sign the document's current state with `id` (Use a certificate ▸ Digitally sign). Returns
    /// the signed file; the caller saves it and then calls [`Session::mark_signed`]. An empty
    /// `opts.date` takes the session clock.
    pub fn sign(&self, doc: DocId, id: &pdfcraft_sign::DigitalId, mut opts: SignOptions) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        // Encrypted documents are signed under their permissions (the signer checks them).
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        shows_what_is_signed(d, &editor.cos)?;
        if opts.date.is_empty() {
            opts.date = self.signing_date();
        }
        // A typed Password-field value is not signed into the file (#3926), as it isn't saved.
        let cos = drawn_for_first_signature(writable(&editor.cos)?);
        Ok(Arc::new(pdfcraft_sign::sign(&cos, id, &opts)?))
    }

    /// [`Session::sign`], embedding an RFC 3161 signature timestamp (PAdES B-T) produced by
    /// `tsa`. The transport lives with the caller; the engine never opens a socket.
    pub fn sign_with_timestamp(
        &self,
        doc: DocId,
        id: &pdfcraft_sign::DigitalId,
        mut opts: SignOptions,
        tsa: &dyn pdfcraft_sign::TimestampAuthority,
    ) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        shows_what_is_signed(d, &editor.cos)?;
        if opts.date.is_empty() {
            opts.date = self.signing_date();
        }
        let cos = drawn_for_first_signature(writable(&editor.cos)?);
        let signed = Arc::new(pdfcraft_sign::sign_with_timestamp(&cos, id, &opts, tsa)?);
        // Checked like a save before anyone writes it (#2166).
        self.check_save(doc, &signed)?;
        Ok(signed)
    }

    /// Append a standalone document timestamp (RFC 3161, `/ETSI.RFC3161`) covering the file's
    /// current state. An empty `date` takes the session clock; the transport is the caller's.
    pub fn timestamp_document(&self, doc: DocId, tsa: &dyn pdfcraft_sign::TimestampAuthority, date: String) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        shows_what_is_signed(d, &editor.cos)?;
        let date = if date.is_empty() { self.signing_date() } else { date };
        let cos = writable(&editor.cos)?;
        let stamped = Arc::new(pdfcraft_sign::timestamp_document(&cos, tsa, &date)?);
        self.check_save(doc, &stamped)?;
        Ok(stamped)
    }

    /// Embed revocation evidence into the catalog's `/DSS` with `/VRI` entries per signature
    /// (PAdES B-LT): an incremental update that never rewrites signed bytes.
    pub fn embed_ltv(&self, doc: DocId, evidence: &pdfcraft_sign::dss::Evidence) -> Result<Arc<Vec<u8>>, EditError> {
        let d = self.get(doc).ok_or(EditError::NoDocument)?;
        let editor = d.editor.as_ref().ok_or_else(|| EditError::ReadOnly(d.read_only_reason.clone().unwrap_or_default()))?;
        // It writes the rebuilt graph too, so it is held to what the page shows, as signing is.
        shows_what_is_signed(d, &editor.cos)?;
        let cos = writable(&editor.cos)?;
        let embedded = Arc::new(pdfcraft_sign::dss::embed(&cos, evidence)?);
        self.check_save(doc, &embedded)?;
        Ok(embedded)
    }

    /// Record that the signed file `bytes` was saved (to `path`): like [`Session::mark_saved`],
    /// and the edit history before signing is dropped (signing can't be undone).
    pub fn mark_signed(&mut self, id: DocId, bytes: Arc<Vec<u8>>, path: Option<String>) -> Result<(), EditError> {
        self.mark_saved(id, bytes, path)?;
        let doc = self.doc_mut(id)?;
        if let Some(e) = doc.editor.as_mut() {
            e.undo.clear();
            e.redo.clear();
        }
        Ok(())
    }
}

/// Check whether `doc` is signed before allowing a full rewrite, scanning deferred standalone
/// document timestamps if Stage 1 skipped them.
fn is_signed_for_full_save(doc: &Document) -> bool {
    if doc.is_signed() {
        return true;
    }
    if doc.sig_timestamps_scanned {
        return false;
    }
    let Some(editor) = doc.editor.as_ref() else {
        return false;
    };
    let (sig_cos, sig_bytes) = match &editor.as_opened {
        Some(o) if !editor.cos.is_modified() && Arc::ptr_eq(editor.cos.bytes(), &editor.saved) => (&o.cos, o.bytes.as_slice()),
        _ => (&editor.cos, editor.saved.as_slice()),
    };
    pdfcraft_sign::pdf::list_standalone_timestamps_cached(sig_cos, sig_bytes, &doc.trust, &doc.sig_cache, &std::collections::HashSet::new())
        .iter()
        .any(|s| s.signed)
}

/// Rebase undo/redo CoW snapshots with matching encryption `keys` onto `reopened` so saved history
/// releases superseded base PDF buffers while preserving bit-exact undo state.
fn rebase_history_onto(
    undo: &mut [crate::history::Snapshot],
    redo: &mut [crate::history::Snapshot],
    reopened: &pdfcraft_cos::Document,
    keys: &Keys,
    saved_keys: &[u32],
) {
    for snap in undo.iter_mut().chain(redo.iter_mut()) {
        if snap.keys == *keys {
            snap.cos.rebase_onto(reopened, saved_keys);
        }
    }
}

/// Update a document's file name and path when a save targeted a new path.
fn apply_saved_path(doc: &mut Document, path: Option<String>) {
    if let Some(p) = path {
        doc.name = std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
        doc.path = Some(p);
    }
}

/// Fast incremental save path: advance `base_bytes` and materialized slots without reparsing or
/// evicting `base_parsed`.
fn apply_incremental_save_fast_path(runtime: &RenderRuntime, doc: &mut Document, bytes: Arc<Vec<u8>>, has_typed_passwords: bool) {
    doc.base_bytes = bytes.clone();
    doc.materialized_bytes = if has_typed_passwords { OnceLock::new() } else { OnceLock::from(bytes.clone()) };
    if !Arc::ptr_eq(&bytes, &doc.base_display_for_bytes) {
        doc.materialized_display = OnceLock::new();
        let base_id = doc.base_parsed.id();
        let old_mat = doc.materialized_parsed.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(old) = old_mat
            && old.id() != base_id
        {
            runtime.evict(old.id());
        }
    }
    doc.approx_file_size = bytes.len();
    doc.info.file_size = bytes.len();
    doc.record_impact(EditImpact::none());
}

/// Sync restored password values back into the live XFA datasets after rebasing on a saved file.
fn sync_saved_xfa_datasets(cos: &mut pdfcraft_cos::Document, template: Option<&pdfcraft_xfa::model::Template>) {
    let mut datasets = None;
    // `eprintln!` panics on a broken stderr pipe, which would leave the document half rebased.
    match xfa_sync_datasets(cos, template, &mut datasets) {
        Ok(warnings) if warnings.is_empty() => {}
        // The warnings can name form fields, so only their number is printed.
        Ok(warnings) => {
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("syncing the XFA datasets after saving was incomplete: {} warning(s)\n", warnings.len()),
            );
        }
        Err(e) => {
            let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("syncing the XFA datasets after saving failed: {e}\n"));
        }
    }
}

/// Fast check using the already-hydrated form index so saving a document with no password fields
/// and no XFA avoids scanning every page's annotations for `/Ff` Password flags.
fn doc_may_have_password_fields(doc: &Document) -> bool {
    !doc.is_scan_complete()
        || doc.info.xfa.is_some()
        || doc.form.iter().any(|f| f.kind == pdfcraft_forms::FieldKind::Text && f.has(pdfcraft_forms::flags::PASSWORD))
}

/// Fast pre-filter for incremental saves: an incremental save that preserves all prior objects
/// can only introduce a first signature if catalog/AcroForm hints or one of the newly modified
/// objects looks like a signature or document timestamp.
fn incremental_save_may_have_new_signature(reopened: &pdfcraft_cos::Document, saved_keys: &[u32]) -> bool {
    if pdfcraft_sign::pdf::has_signature_or_timestamp_hints(reopened) {
        return true;
    }
    saved_keys.iter().any(|&num| {
        let obj = reopened.get(pdfcraft_cos::ObjRef::new(num, reopened.generation(num)));
        let Some(d) = obj.as_dict() else {
            return false;
        };
        d.contains(b"ByteRange") || matches!(d.name(b"Type"), Some(b"Sig" | b"DocTimeStamp")) || d.name(b"FT") == Some(b"Sig")
    })
}

/// Serialize `cos` for [`Session::execute_save_job`] (incremental or full rewrite).
fn serialize_save_input(cos: &pdfcraft_cos::Document, input: &SaveJobInput) -> Result<Arc<Vec<u8>>, EditError> {
    if input.full {
        let opts = SaveOptions { mod_date: input.mod_date.clone(), ..SaveOptions::default() };
        let clean = if input.may_have_password_fields { writable(cos)? } else { std::borrow::Cow::Borrowed(cos) };
        return guard(|| write_full(&clean, &opts)).map_err(EditError::Write)?.map(Arc::new).map_err(|e| EditError::Write(e.to_string()));
    }
    let on_saved = Arc::ptr_eq(cos.bytes(), &input.saved_base);
    if !cos.is_modified() && on_saved && (!cos.reconstructed() || input.is_signed) {
        return Ok(input.saved_base.clone());
    }
    let opts = SaveOptions { mod_date: input.mod_date.clone(), drop_unlinked: true, ..SaveOptions::default() };
    let rewrite = cos.full_save_required() || cos.encryption_changed() || cos.revisions().is_empty();
    let clean = if input.may_have_password_fields { writable(cos)? } else { std::borrow::Cow::Borrowed(cos) };
    guard(|| {
        if on_saved || rewrite {
            write_incremental(&clean, &opts)
        } else {
            let mut base = pdfcraft_cos::Document::open_with_password(input.saved_base.clone(), input.saved_keys.reopen.as_deref())?;
            base.overlay_changes_from(&clean)?;
            write_incremental(&base, &opts)
        }
    })
    .map_err(EditError::Write)?
    .map(Arc::new)
    .map_err(|e| EditError::Write(e.to_string()))
}

/// Refuse to sign a rebuilt file whose page can show an object the signed file leaves out (#6759).
/// The page is drawn from the damaged bytes, which the renderer rebuilds on its own, while signing
/// writes the object graph rebuilt here in full. The check sees them differ where the document
/// reaches two generations of one object number, each with a plain `N G obj` header
/// ([`pdfcraft_cos::Document::rebuilt_with_unsettled_generations`]): the renderer draws both, and
/// the graph keeps one. Any other rebuilt file, such as one with no cross-reference table at all,
/// signs as before.
///
/// It compares plain headers only, so one case is not seen: with a broken cross-reference table,
/// an object stream holding `3 0` and a later plain `3 1 obj` holding another version. The
/// renderer shows the first, the writer saves the second, and nothing flags it. That belongs to
/// the rebuild in craft-libs (`craft_pdf::cos`, its reader's `reconstruct`), which should follow
/// the renderer there or set the flag; it is not fixed here.
///
/// Saving the file clears the flag: from then on the page shows the rewrite that is signed. An
/// edit does not, because the page the signer saw can still be the damaged file's: the signing
/// step itself can make the first edit (a field value typed while the save picker was open, or a
/// form script run before signing) with no redraw before the signature.
fn shows_what_is_signed(d: &Document, cos: &pdfcraft_cos::Document) -> Result<(), EditError> {
    if !cos.rebuilt_with_unsettled_generations() {
        return Ok(());
    }
    if d.is_signed() {
        return Err(EditError::SignedRewrite("Signing this repaired file".into()));
    }
    Err(EditError::Sign(
        "this file was damaged and was repaired when it was opened: save it first, then sign the saved file, so the signature covers the repaired file the page shows".into(),
    ))
}

/// `cos` with its form fields drawn, when the signature about to be made is the document's first
/// and the form sets `/NeedAppearances` (#5939). That signature removes the flag, after which
/// viewers show each field's stored appearance; a filled field whose stored appearance draws no
/// text (an empty placeholder such as `/Tx BMC EMC`, or a stale look) would go blank. So every
/// text and choice field is drawn from its value first, as the document is displayed
/// ([`pdfcraft_forms::with_field_appearances`]), and the signature covers that look.
///
/// One exception: where PdfCraft's drawing would show a character as `?` (the field's font can't
/// hold it) and the field's own appearance draws text, the field keeps its own appearance, which
/// the program that filled it drew with a font that has the character. A field whose own
/// appearance draws no text gets PdfCraft's drawing, `?` and all. Later signatures change
/// nothing here: redrawing would count as a change to the earlier signatures.
fn drawn_for_first_signature(cos: std::borrow::Cow<'_, pdfcraft_cos::Document>) -> std::borrow::Cow<'_, pdfcraft_cos::Document> {
    use pdfcraft_forms::FieldKind;
    if !pdfcraft_forms::need_appearances(&cos) || pdfcraft_sign::has_signatures(&cos) {
        return cos;
    }
    let Some(mut drawn) = pdfcraft_forms::with_field_appearances(&cos) else { return cos };
    for f in pdfcraft_forms::fields(&cos) {
        if !matches!(f.kind, FieldKind::Text | FieldKind::Combo | FieldKind::List) {
            continue;
        }
        for w in &f.widgets {
            let own = cos.get(w.obj).as_dict().filter(|d| draws_text(&cos, d)).and_then(|d| d.get(b"AP").cloned());
            // `.1`: the first character the drawing showed as `?`.
            if let Some(ap) = own
                && pdfcraft_forms::appearance::field_appearance_drawn(&cos, &f, w, &f.value, true).1.is_some()
            {
                drawn.update_dict(w.obj, |d| d.set(b"AP".to_vec(), ap)).ok();
            }
        }
    }
    std::borrow::Cow::Owned(drawn)
}

/// Whether the widget's normal appearance stream (`/AP /N`) shows text, itself or through the
/// form XObjects it paints (a background-only one doesn't count).
fn draws_text(cos: &pdfcraft_cos::Document, widget: &pdfcraft_cos::Dict) -> bool {
    let ap = widget.get(b"AP").map(|ap| cos.resolve(ap));
    let normal = ap.as_deref().and_then(|ap| ap.as_dict()).and_then(|ap| ap.get(b"N")).map(|n| cos.resolve(n));
    let Some(pdfcraft_cos::Object::Stream(s)) = normal.as_deref() else { return false };
    stream_draws_text(cos, s, &mut 16)
}

/// Whether the form stream `s` shows text, following `Do` into its form XObjects. `budget` caps
/// the streams opened along the way; running out (deep nesting, a cycle, many XObjects) counts
/// as text, so the field keeps its own appearance as it would without the look inside.
fn stream_draws_text(cos: &pdfcraft_cos::Document, s: &pdfcraft_cos::Stream, budget: &mut u8) -> bool {
    let Ok(data) = s.decoded() else { return false };
    let resources = s.dict.get(b"Resources").map(|r| cos.resolve(r));
    let xobjects = resources.as_deref().and_then(|r| r.as_dict()).and_then(|r| r.get(b"XObject")).map(|x| cos.resolve(x));
    for op in pdfcraft_content::ops(&data) {
        match op.op.as_slice() {
            b"Tj" | b"TJ" | b"'" | b"\"" => return true,
            b"Do" => {
                let name = op.operands.first().and_then(|n| n.as_name());
                let x = name.and_then(|n| xobjects.as_deref().and_then(|x| x.as_dict()).and_then(|x| x.get(n))).map(|x| cos.resolve(x));
                let Some(pdfcraft_cos::Object::Stream(f)) = x.as_deref() else { continue };
                if f.dict.name(b"Subtype") != Some(b"Form") {
                    continue;
                }
                if *budget == 0 {
                    return true;
                }
                *budget -= 1;
                if stream_draws_text(cos, f, budget) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod rebase_tests {
    use std::sync::Arc;

    use crate::{Edit, NewAnnotation, NoteIcon, Session, Shape, Style};

    #[test]
    fn incremental_save_rebases_undo_history_and_releases_old_buffers() {
        let mut session = Session::new().with_clock(|| 1_700_000_000);
        let id = session.open("doc.pdf", None, Arc::new(crate::tests::fixture(2)), None).unwrap();
        let shape = Shape::Note { at: [30.0, 40.0], icon: NoteIcon::Comment };

        // Edit 1 + incremental save v2.
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 0,
                    style: Style::default_for(&shape),
                    shape: shape.clone(),
                    contents: "Note 1".into(),
                    author: "Ada".into(),
                }),
            )
            .unwrap();
        let prep_v2 = Session::execute_save_job(session.prepare_save_job(id, false).unwrap()).unwrap();
        let v2_bytes = prep_v2.bytes.clone();
        let weak_v2 = Arc::downgrade(&v2_bytes);
        session.commit_saved(id, prep_v2, None).unwrap();
        {
            let editor = session.get(id).unwrap().editor.as_ref().unwrap();
            assert_eq!(editor.undo.len(), 1);
            assert!(Arc::ptr_eq(editor.undo[0].cos.bytes(), &v2_bytes), "undo snapshot rebased onto v2");
        }

        // Edit 2 + incremental save v3: v2 must be completely released once dropped.
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 1,
                    style: Style::default_for(&shape),
                    shape,
                    contents: "Note 2".into(),
                    author: "Ada".into(),
                }),
            )
            .unwrap();
        let prep_v3 = Session::execute_save_job(session.prepare_save_job(id, false).unwrap()).unwrap();
        let v3_bytes = prep_v3.bytes.clone();
        session.commit_saved(id, prep_v3, None).unwrap();
        drop(v2_bytes);
        assert!(weak_v2.upgrade().is_none(), "intermediate saved buffer v2 must be released after rebasing onto v3");
        {
            let doc = session.get(id).unwrap();
            let editor = doc.editor.as_ref().unwrap();
            assert_eq!(editor.undo.len(), 2);
            for snap in &editor.undo {
                assert!(Arc::ptr_eq(snap.cos.bytes(), &v3_bytes), "every undo snapshot must share v3");
            }
            assert!(!doc.dirty);
        }

        // Undo past both saves preserves bit-exact annotation states and dirty tracking.
        session.undo(id).unwrap();
        {
            let doc = session.get(id).unwrap();
            assert!(doc.dirty, "undoing past save marks document dirty");
            assert_eq!(doc.info.annotations.len(), 1);
            assert_eq!(doc.info.annotations[0].contents.as_deref(), Some("Note 1"));
        }
        session.undo(id).unwrap();
        {
            let doc = session.get(id).unwrap();
            assert!(doc.dirty);
            assert!(doc.info.annotations.is_empty());
        }
        session.redo(id).unwrap();
        session.redo(id).unwrap();
        {
            let doc = session.get(id).unwrap();
            assert!(!doc.dirty, "redoing back to saved state clears dirty");
            assert_eq!(doc.info.annotations.len(), 2);
        }
    }
}
