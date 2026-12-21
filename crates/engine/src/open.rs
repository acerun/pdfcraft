//! Opening a document: preparing it away from the session, then registering it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use pdfcraft_cos::{SaveOptions, write_incremental};
use pdfcraft_render::{DocInfo, InspectOptions, OpenError, ParsedPdf, ParsedPdfHandle, RenderConfig, inspect_structure_full, inspect_with_cos};

use crate::document::base_display_without_comments;
use crate::history::{AsOpened, Editor, Keys, PageRefCache, SharedAppearanceCache, SharedFieldAppearanceCache, TextBlocksCache};
use crate::{
    DocId, Document, EditImpact, Session, SignatureInfo, StatusCaptions, TrustStore, XFA_SCRIPTS_OFF, XfaLayout, editor_signatures,
    fill_missing_info_fields, guard, js, note_warnings, print_preview_layers, recovered_render_password, same_pages, xfa, xfa_layout,
    xfa_values_from_datasets,
};

/// Minimum page count above which [`OpenMode::Progressive`] defers full structure, form,
/// standalone-timestamp, and shared-review annotation scanning to Stage 2.
pub const PROGRESSIVE_PAGE_THRESHOLD: usize = 64;

/// Number of leading pages inspected eagerly during Stage 1 of [`OpenMode::Progressive`].
const PROGRESSIVE_INITIAL_PAGES: usize = 8;

/// Whether opening a large document runs full structure/form/signature scanning upfront
/// or defers off-screen pages to a background hydration pass after the first pixel is ready.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenMode {
    /// Complete upfront inspection (default for CLI, MCP, automation, and tests).
    #[default]
    Complete,
    /// 2-stage progressive open for interactive GUI documents with >64 pages.
    Progressive,
}

/// Immutable session state needed while a document is prepared away from its owning thread.
#[derive(Clone)]
pub struct OpenContext {
    now: Option<i64>,
    js_off: bool,
    trust: Arc<TrustStore>,
    highlight: bool,
    captions: Arc<StatusCaptions>,
    xfa_time_scale: u32,
    mode: OpenMode,
}

/// A fully prepared document that has not yet been registered in a session.
pub struct PreparedDocument {
    document: Document,
}

/// Detached snapshot of a progressively-opened document for running Stage 2 hydration
/// off the UI thread via [`execute_background_scan`] and committing via
/// [`Session::commit_background_scan`].
pub struct BackgroundScanInput {
    doc_id: DocId,
    content_generation: u64,
    reload_generation: u64,
    bytes: Arc<Vec<u8>>,
    cos: Option<pdfcraft_cos::Document>,
    password: Option<String>,
    pages: Vec<pdfcraft_render::PageInfo>,
    trust: Arc<TrustStore>,
    captions: Arc<StatusCaptions>,
    sig_cache: Arc<pdfcraft_sign::DigestCache>,
    existing_signatures: Arc<Vec<SignatureInfo>>,
    sig_timestamps_scanned: bool,
    stage1_had_custom_display: bool,
    as_opened: Option<AsOpened>,
}

impl BackgroundScanInput {
    /// Target document identifier in the owning [`Session`].
    pub fn doc_id(&self) -> DocId {
        self.doc_id
    }

    /// Snapshot of the document bytes, allowing callers to compute a content digest on the same
    /// worker thread without re-borrowing the session.
    pub fn bytes(&self) -> &Arc<Vec<u8>> {
        &self.bytes
    }
}

/// Result of Stage 2 background hydration ([`execute_background_scan`]), ready to be
/// atomically installed via [`Session::commit_background_scan`].
pub struct BackgroundScanResult {
    doc_id: DocId,
    content_generation: u64,
    reload_generation: u64,
    structure: Result<DocInfo, String>,
    form: Vec<pdfcraft_forms::Field>,
    adopted_page_fields: usize,
    signatures: Option<Vec<SignatureInfo>>,
    display_copy: Option<Arc<Vec<u8>>>,
    display_repair_note: Option<String>,
    appearances: Option<crate::AppearanceCache>,
    field_appearances: Option<pdfcraft_forms::FieldAppearanceCache>,
    shared_review_sync: crate::shared_review::SyncTracker,
    trust: Arc<TrustStore>,
    captions: Arc<StatusCaptions>,
}

impl BackgroundScanResult {
    /// Target document identifier in the owning [`Session`].
    pub fn doc_id(&self) -> DocId {
        self.doc_id
    }
}

struct DocumentOpenData<'a> {
    name: String,
    path: Option<String>,
    bytes: Arc<Vec<u8>>,
    /// The file as read, before opening appended any revision in memory (see `Editor::file`).
    file: Arc<Vec<u8>>,
    info: DocInfo,
    raw_parsed: Arc<ParsedPdf>,
    structure: Result<Result<pdfcraft_cos::Document, pdfcraft_cos::CosError>, Box<dyn std::any::Any + Send>>,
    render_password: Option<String>,
    password: Option<&'a str>,
    xfa: Option<XfaLayout>,
    /// The file as read, when opening appended revisions to it ([`crate::history::AsOpened`]).
    as_opened: Option<AsOpened>,
    /// Whether this document stays in Stage 1 progressive mode (deferred Stage 2 pending).
    progressive: bool,
}

impl OpenContext {
    /// This context with Highlight fields `on`, which the document's scripts read as
    /// `app.runtimeHighlight` while it opens. A new document opens with the remembered setting
    /// while the session keeps the one of the document in front, which its scripts read.
    pub fn with_highlight(mut self, on: bool) -> Self {
        self.highlight = on;
        self
    }

    /// Choose whether large documents open in two progressive stages or complete inspection
    /// upfront (default: [`OpenMode::Complete`]).
    pub fn with_mode(mut self, mode: OpenMode) -> Self {
        self.mode = mode;
        self
    }

    /// Prepare a document without mutating the session that supplied this context.
    pub fn prepare_open(
        &self,
        name: impl Into<String>,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        let name = name.into();
        guard(|| Session::prepare_open_unguarded(self, name, path, bytes, password))
            .unwrap_or_else(|m| Err(OpenError::Invalid(format!("reading it failed unexpectedly ({m})"))))
    }
}

/// Run Stage 2 background hydration off the UI thread with no session lock.
pub fn execute_background_scan(input: BackgroundScanInput) -> BackgroundScanResult {
    let BackgroundScanInput {
        doc_id,
        content_generation,
        reload_generation,
        bytes,
        cos,
        password,
        pages,
        trust,
        captions,
        sig_cache,
        existing_signatures,
        sig_timestamps_scanned,
        stage1_had_custom_display,
        as_opened,
    } = input;

    let inspect_opts = InspectOptions { skip_fonts: true, skip_transitions: true, page_window: None };
    let structure = guard(|| inspect_structure_full(&bytes, cos.as_ref(), password.as_deref(), &pages, &inspect_opts))
        .unwrap_or_else(|m| Err(format!("background structure scan crashed ({m})")));

    let Some(cos) = cos else {
        return BackgroundScanResult {
            doc_id,
            content_generation,
            reload_generation,
            structure,
            form: Vec::new(),
            adopted_page_fields: 0,
            signatures: None,
            display_copy: None,
            display_repair_note: None,
            appearances: None,
            field_appearances: None,
            shared_review_sync: Default::default(),
            trust,
            captions,
        };
    };

    let (form, adopted_page_fields) = guard(|| {
        let mut fields = pdfcraft_forms::fields_with_adopted(&cos);
        xfa::mark_script_buttons(&cos, &mut fields.items);
        (fields.items, fields.adopted_page_fields)
    })
    .unwrap_or_default();

    let (sig_cos, sig_bytes): (&pdfcraft_cos::Document, &[u8]) = match as_opened.as_ref() {
        Some(o) if !cos.is_modified() => (&o.cos, &o.bytes),
        _ => (&cos, &bytes),
    };
    let mut merged_signatures = if sig_timestamps_scanned {
        None
    } else {
        let stamps = guard(|| pdfcraft_sign::pdf::list_standalone_timestamps_cached(sig_cos, sig_bytes, &trust, &sig_cache, &HashSet::new()))
            .unwrap_or_default();
        if stamps.is_empty() {
            None
        } else {
            let mut next = (*existing_signatures).clone();
            insert_standalone_timestamps(&mut next, stamps);
            Some(next)
        }
    };

    let mut appearances_cache = crate::AppearanceCache::default();
    let mut field_appearances_cache = pdfcraft_forms::FieldAppearanceCache::default();
    let mut sigs_for_display = merged_signatures.clone().unwrap_or_else(|| (*existing_signatures).clone());
    let display_args =
        DeferredDisplayArgs { cos: &cos, captions: &captions, stage1_had_custom_display, signatures_changed: merged_signatures.is_some() };
    let display_outcome =
        guard(|| build_deferred_display_copy(&display_args, &mut sigs_for_display, &mut appearances_cache, &mut field_appearances_cache))
            .unwrap_or(DeferredDisplayOutcome { display_copy: None, repair_note: None, signatures_updated: false });
    if display_outcome.signatures_updated {
        merged_signatures = Some(sigs_for_display);
    }

    let has_annots = structure.as_ref().is_ok_and(|info| !info.annotations.is_empty());
    let shared_review_sync =
        if has_annots { guard(|| crate::shared_review::SyncTracker::from_document(&cos)).unwrap_or_default() } else { Default::default() };

    // Populate the deferred xref/header generation consistency audit on the shared OnceLock.
    let _ = guard(|| cos.audit_xref_generations());
    cos.clear_caches();

    BackgroundScanResult {
        doc_id,
        content_generation,
        reload_generation,
        structure,
        form,
        adopted_page_fields,
        signatures: merged_signatures,
        display_copy: display_outcome.display_copy,
        display_repair_note: display_outcome.repair_note,
        appearances: Some(appearances_cache),
        field_appearances: Some(field_appearances_cache),
        shared_review_sync,
        trust,
        captions,
    }
}

impl Session {
    /// Snapshot the session state that affects open-time scripts, dates and signature trust.
    pub fn open_context(&self) -> OpenContext {
        OpenContext {
            now: self.now(),
            js_off: self.js_off,
            trust: self.trust.clone(),
            highlight: self.field_highlight,
            captions: self.captions.clone(),
            xfa_time_scale: self.xfa_time_scale.unwrap_or(1),
            mode: OpenMode::Complete,
        }
    }

    /// Prepare a document without adding it to this session.
    pub fn prepare_open(
        &self,
        name: impl Into<String>,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        self.open_context().prepare_open(name, path, bytes, password)
    }

    /// Register a prepared document. This is the only open step that mutates the session.
    pub fn commit_open(&mut self, prepared: PreparedDocument) -> DocId {
        self.next_id += 1;
        let id = DocId(self.next_id);
        let mut document = prepared.document;
        document.id = id;
        // Trust or the interface language may have changed while it was prepared on another
        // thread.
        if !Arc::ptr_eq(&document.trust, &self.trust) {
            document.captions = self.captions.clone();
            Self::revalidate(&self.render_runtime, &mut document, self.trust.clone());
        } else if *document.captions != *self.captions {
            Self::draw_captions(&self.render_runtime, &mut document, self.captions.clone());
        }
        let run_now = document.scan_complete;
        document.open_scripts_pending = !run_now;
        self.docs.push(document);
        if run_now {
            self.run_open_scripts(id);
        }
        id
    }

    /// Synchronous convenience API used by the CLI and automation.
    pub fn open(&mut self, name: impl Into<String>, path: Option<String>, bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<DocId, OpenError> {
        let prepared = self.prepare_open(name, path, bytes, password)?;
        Ok(self.commit_open(prepared))
    }

    /// Snapshot immutable state of document `id` for Stage 2 background hydration off the UI
    /// thread. Returns `None` if `id` does not exist or has already completed scanning.
    pub fn prepare_background_scan(&self, id: DocId) -> Option<BackgroundScanInput> {
        let doc = self.get(id)?;
        if doc.scan_complete {
            return None;
        }
        let (cos, as_opened) = match doc.editor.as_ref() {
            Some(editor) => (Some(editor.cos.clone()), editor.as_opened.clone()),
            None => (None, None),
        };
        Some(BackgroundScanInput {
            doc_id: id,
            content_generation: doc.content_generation,
            reload_generation: doc.reload_generation,
            bytes: doc.base_bytes.clone(),
            cos,
            password: doc.password.clone(),
            pages: doc.info.pages.clone(),
            trust: doc.trust.clone(),
            captions: doc.captions.clone(),
            sig_cache: doc.sig_cache.clone(),
            existing_signatures: doc.signatures.clone(),
            sig_timestamps_scanned: doc.sig_timestamps_scanned,
            stage1_had_custom_display: !Arc::ptr_eq(&doc.base_display, &doc.base_bytes),
            as_opened,
        })
    }

    /// Associated alias of [`execute_background_scan`].
    pub fn execute_background_scan(input: BackgroundScanInput) -> BackgroundScanResult {
        execute_background_scan(input)
    }

    /// Atomically install a Stage 2 [`BackgroundScanResult`] if the document is still open,
    /// incomplete, and at the same `(content_generation, reload_generation)`.
    ///
    /// Leaves `content_generation` untouched so rendered page rasters remain warm in cache.
    pub fn commit_background_scan(&mut self, result: BackgroundScanResult) -> bool {
        let doc_id = result.doc_id;
        let run_scripts = {
            let Ok((doc, runtime)) = self.doc_and_runtime_mut(doc_id) else {
                return false;
            };
            if doc.scan_complete || doc.content_generation != result.content_generation || doc.reload_generation != result.reload_generation {
                return false;
            }

            apply_background_structure(doc, result.structure);
            doc.form = Arc::new(result.form);
            if let Some(editor) = doc.editor.as_mut() {
                note_adopted_page_fields(&mut editor.cos, result.adopted_page_fields);
            }

            let display_changed = apply_background_display(
                runtime,
                doc,
                BackgroundDisplayUpdate {
                    signatures: result.signatures,
                    display_copy: result.display_copy,
                    display_repair_note: result.display_repair_note,
                    appearances: result.appearances,
                    field_appearances: result.field_appearances,
                    trust: result.trust,
                    captions: result.captions,
                },
            );

            doc.sig_timestamps_scanned = true;
            if doc.shared_review_sync.synced_once {
                doc.shared_review_sync.initial_embedded = result.shared_review_sync.initial_embedded;
            } else {
                doc.shared_review_sync = result.shared_review_sync;
            }
            doc.bump_review_sync_generation();
            doc.scan_complete = true;
            doc.generation += 1;
            if let Some(editor) = doc.editor.as_ref() {
                editor.cos.clear_caches();
            }
            doc.record_impact(if display_changed { EditImpact::all() } else { EditImpact::none() });
            std::mem::take(&mut doc.open_scripts_pending)
        };
        if run_scripts {
            self.run_open_scripts(doc_id);
        }
        true
    }

    /// Synchronously complete Stage 2 hydration if `id` was opened progressively and has not yet
    /// finished scanning. Fast O(1) no-op once [`Document::is_scan_complete`] is `true`.
    pub fn ensure_scan_complete(&mut self, id: DocId) {
        if let Some(input) = self.prepare_background_scan(id) {
            let result = execute_background_scan(input);
            let _ = self.commit_background_scan(result);
        }
    }

    /// What [`OpenContext::prepare_open`] runs inside its panic guard: read, decrypt and lay out
    /// the document, and run an XFA form's opening scripts.
    fn prepare_open_unguarded(
        context: &OpenContext,
        name: String,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        let file = bytes.clone();
        let cos = std::panic::catch_unwind(|| pdfcraft_cos::Document::open_with_password(bytes.clone(), password));
        let cos_ref = match &cos {
            Ok(Ok(d)) => Some(d),
            _ => None,
        };
        let initial_inspect_opts = match context.mode {
            OpenMode::Complete => InspectOptions::full(),
            OpenMode::Progressive => InspectOptions::progressive((0..PROGRESSIVE_INITIAL_PAGES).collect()),
        };
        let ((mut info, raw_parsed), render_password) = inspect_opening(&bytes, cos_ref, password, &initial_inspect_opts)?;
        // Documents at or below the threshold — and all XFA forms — finish full inspection
        // synchronously here so small documents and XFA layouts behave identically to Complete.
        let progressive = context.mode == OpenMode::Progressive && info.pages.len() > PROGRESSIVE_PAGE_THRESHOLD && info.xfa.is_none();
        if context.mode == OpenMode::Progressive && !progressive {
            finish_full_structure_sync(&mut info, &bytes, cos_ref, render_password.as_deref());
        }
        // A dynamic XFA form is a shell around an XML template; lay the template out into real
        // pages and fields so the rest of the engine works on it. The original bytes stay: the
        // laid-out form is one appended revision.
        let opts = SaveOptions { mod_date: context.now.map(pdfcraft_cos::pdf_date), ..SaveOptions::default() };
        // Write `work` as one more revision and reopen it: what the document then is. The notes
        // about damage repaired while reading the file stay with it (Document Properties), once.
        type RebasedDoc = (Arc<Vec<u8>>, DocInfo, Arc<ParsedPdf>, pdfcraft_cos::Document);
        let rebase = |work: &pdfcraft_cos::Document| -> Result<RebasedDoc, String> {
            let new_bytes = write_incremental(work, &opts).map(Arc::new).map_err(|e| e.to_string())?;
            let mut new_cos = pdfcraft_cos::Document::open_with_password(new_bytes.clone(), password).map_err(|e| e.to_string())?;
            let (new_info, new_parsed) =
                inspect_with_cos(new_bytes.clone(), Some(&new_cos), render_password.as_deref(), &InspectOptions::full(), None)
                    .map_err(|e| e.to_string())?;
            for line in work.repair_log() {
                if !new_cos.repair_log().contains(line) {
                    new_cos.note_repair(line.clone());
                }
            }
            Ok((new_bytes, new_info, new_parsed, new_cos))
        };
        // The file as read, for its signatures: opening an XFA form may append revisions below.
        let as_read = match (&info.xfa, &cos) {
            (Some(_), Ok(Ok(c))) => Some(AsOpened { cos: c.clone(), bytes: bytes.clone() }),
            _ => None,
        };
        let (bytes, info, raw_parsed, cos, xfa) = match (info.xfa, cos) {
            (Some(pdfcraft_render::Xfa::Dynamic), Ok(Ok(cos))) if pdfcraft_xfa::existing_layout(&cos).is_none() => {
                let mut work = cos.clone();
                let laid_out = guard(|| xfa_layout(&mut work))
                    .unwrap_or_else(|m| Err(format!("laying it out failed unexpectedly ({m})")))
                    .and_then(|report| rebase(&work).map(|(b, i, p, c)| (b, i, p, c, report)));
                match laid_out {
                    Ok((b, i, p, c, report)) => (b, i, p, Ok(Ok(c)), Some(report)),
                    Err(e) => {
                        let mut info = info;
                        info.warnings.push(format!("This dynamic XFA form could not be laid out: {e}"));
                        (bytes, info, raw_parsed, Ok(Ok(cos)), None)
                    }
                }
            }
            // A static XFA form, or a dynamic one laid out earlier: its datasets may hold values
            // filled in by another viewer since; give the fields those values.
            (Some(_), Ok(Ok(cos))) => {
                let report = pdfcraft_xfa::existing_layout(&cos);
                let mut work = cos.clone();
                let synced =
                    guard(|| xfa_values_from_datasets(&mut work)).unwrap_or_else(|m| Err(format!("reading its data failed unexpectedly ({m})")));
                match synced {
                    Ok(names) if names.is_empty() => (bytes, info, raw_parsed, Ok(Ok(cos)), report),
                    Ok(names) => match rebase(&work) {
                        Ok((b, mut i, p, c)) => {
                            // The fields were rewritten from the XFA data: say so, and which.
                            let shown: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
                            let more = if names.len() > shown.len() { format!(" and {} more", names.len() - shown.len()) } else { String::new() };
                            i.warnings.push(format!(
                                "{} form field value{} were taken from this form's XFA data (filled in by another viewer): {}{more}",
                                names.len(),
                                if names.len() == 1 { "" } else { "s" },
                                shown.join(", ")
                            ));
                            (b, i, p, Ok(Ok(c)), report)
                        }
                        Err(e) => {
                            let mut info = info;
                            info.warnings.push(format!("The values in this form's XFA data could not be applied: {e}"));
                            (bytes, info, raw_parsed, Ok(Ok(cos)), report)
                        }
                    },
                    Err(e) => {
                        let mut info = info;
                        info.warnings.push(format!("The values in this form's XFA data could not be applied: {e}"));
                        (bytes, info, raw_parsed, Ok(Ok(cos)), report)
                    }
                }
            }
            (_, cos) => (bytes, info, raw_parsed, cos, None),
        };
        // A laid-out XFA form: its initialize and calculate scripts run now, as on opening in
        // Acrobat; what they change is one more revision, still nothing to save.
        let mut script_output = js::JsOutput::default();
        let mut ran_away = false;
        let xfa_template = match (&xfa, &cos) {
            (Some(_), Ok(Ok(c))) => xfa::template(c),
            _ => None,
        };
        let (bytes, info, raw_parsed, cos) = match (&xfa, cos) {
            (Some(_), Ok(Ok(cos))) if !context.js_off => match xfa_template.clone() {
                Some(tpl) => {
                    let mut work = cos.clone();
                    let pages = info.pages.len();
                    let ran = guard(|| {
                        let mut run = xfa::XfaRun {
                            page_count: pages,
                            out: &mut script_output,
                            datasets: None,
                            ran_away: false,
                            highlight: context.highlight,
                            time_scale: context.xfa_time_scale,
                            answers: Default::default(),
                            relaid: false,
                        };
                        let changes = xfa::on_open(&mut work, &tpl, &mut run);
                        if run.ran_away {
                            ran_away = true;
                        }
                        changes
                    })
                    .unwrap_or_else(|m| Err(format!("its scripts failed unexpectedly ({m})")));
                    match ran {
                        Ok(changes) if work.is_modified() => match rebase(&work) {
                            Ok((b, mut i, p, c)) => {
                                // The file as saved differs from what opening shows: say so.
                                if !changes.is_empty() {
                                    i.warnings.push(format!(
                                        "This form's scripts changed it on opening ({}); saving keeps those changes",
                                        changes.describe()
                                    ));
                                }
                                (b, i, p, Ok(Ok(c)))
                            }
                            Err(e) => {
                                script_output.errors.push(format!("The form's scripts could not be applied: {e}"));
                                (bytes, info, raw_parsed, Ok(Ok(cos)))
                            }
                        },
                        Ok(_) => (bytes, info, raw_parsed, Ok(Ok(cos))),
                        Err(e) => {
                            script_output.errors.push(format!("The form's scripts could not run: {e}"));
                            (bytes, info, raw_parsed, Ok(Ok(cos)))
                        }
                    }
                }
                None => (bytes, info, raw_parsed, Ok(Ok(cos))),
            },
            (_, cos) => (bytes, info, raw_parsed, cos),
        };
        // The catalog leads to no page, but the reader found pages by scanning: gather the page
        // objects into a page tree as one more revision, or page edits address none of them
        // (#1656). Kept only when the reader then shows the same pages, and never on a signed
        // document, where writing the repair could rewrite the file under its signatures.
        let (bytes, info, raw_parsed, cos, rebuilt_page_tree) = recover_missing_page_tree(bytes, info, raw_parsed, cos, &context.trust, &rebase);
        let progressive = progressive && !rebuilt_page_tree;
        // XFA notes survive the document being re-read after edits.
        let xfa_warnings: Vec<String> = if info.xfa.is_some() { info.warnings.clone() } else { Vec::new() };
        let as_opened = as_read.filter(|o| !Arc::ptr_eq(&o.bytes, &bytes));
        let mut document = Self::build_document(
            context,
            DocumentOpenData { name, path, bytes, file, info, raw_parsed, structure: cos, render_password, password, xfa, as_opened, progressive },
        );
        // A script that ran away on open turns the form's scripts off for this document.
        document.xfa_template = if ran_away { None } else { xfa_template };
        document.js_output.append(script_output);
        if ran_away {
            document.xfa_scripts_off = true;
            document.js_output.errors.push(XFA_SCRIPTS_OFF.into());
        }
        note_warnings(&mut document.xfa_warnings, &xfa_warnings);
        Ok(PreparedDocument { document })
    }

    /// Build a document record; `commit_open` later registers the prepared document in the session.
    fn build_document(context: &OpenContext, data: DocumentOpenData<'_>) -> Document {
        let DocumentOpenData {
            name,
            path,
            bytes,
            file,
            mut info,
            raw_parsed,
            structure: cos,
            render_password,
            password,
            xfa,
            as_opened,
            progressive,
        } = data;
        let mut config = RenderConfig { password: render_password.as_deref().map(Arc::from), ..Default::default() };
        let (mut editor, read_only_reason) = match cos {
            Ok(Ok(cos)) => {
                let keys = Keys { render: render_password.clone(), reopen: password.map(str::to_owned) };
                let saved = cos.bytes().clone();
                (
                    Some(Editor {
                        cos,
                        saved,
                        file,
                        saved_keys: keys.clone(),
                        unsaved_file: false,
                        undo: Vec::new(),
                        redo: Vec::new(),
                        redaction_lineage: Arc::new(Vec::new()),
                        saved_redaction_lineage: Arc::new(Vec::new()),
                        keys,
                        appearances: SharedAppearanceCache::default(),
                        field_appearances: SharedFieldAppearanceCache::default(),
                        page_refs: PageRefCache::default(),
                        text_blocks: TextBlocksCache::default(),
                        as_opened,
                    }),
                    None,
                )
            }
            Ok(Err(e)) => (None, Some(e.to_string())),
            Err(_) => (None, Some("the document structure could not be read for editing".into())),
        };
        let sig_cache = Arc::new(pdfcraft_sign::DigestCache::default());
        let (mut signatures, sig_timestamps_scanned) = match editor.as_ref() {
            Some(e) if progressive => stage1_signatures(e, &bytes, &context.trust, &sig_cache),
            Some(e) => (editor_signatures(e, &bytes, &context.trust, &sig_cache), true),
            None => (Vec::new(), true),
        };
        // Only a signed file needs keeping as it was read.
        if sig_timestamps_scanned
            && !signatures.iter().any(|s| s.signed)
            && let Some(e) = editor.as_mut()
        {
            e.as_opened = None;
        }
        // The inspection reads only `/Info`; a file stating its title or author only in XMP still
        // shows them (#2373).
        if let Some(e) = &editor {
            fill_missing_info_fields(&mut info, &e.cos);
        }
        // The print preview draws the layers as they print.
        config.print_layers = print_preview_layers(editor.as_ref().map(|e| &e.cos), &info.layers);
        let (display, base_display_omits_comments) = if progressive {
            let d = stage1_display_bytes(editor.as_mut(), &bytes, &mut signatures, &context.captions);
            let omits = editor.is_some() && Arc::ptr_eq(&d, &bytes) && !signatures.iter().any(|s| s.verdict_shown);
            (d, omits)
        } else {
            base_display_without_comments(editor.as_mut(), &bytes, &mut signatures, &context.captions)
        };
        let parsed = if Arc::ptr_eq(&display, &bytes) && (progressive || info.pages.len() <= PROGRESSIVE_PAGE_THRESHOLD) {
            ParsedPdfHandle::from_parsed(raw_parsed)
        } else {
            drop(raw_parsed);
            ParsedPdfHandle::deferred(display.clone(), render_password.as_deref().map(Arc::from))
        };
        let (form, adopted) = if progressive {
            (Vec::new(), 0)
        } else {
            editor
                .as_ref()
                .map(|e| {
                    let mut fields = pdfcraft_forms::fields_with_adopted(&e.cos);
                    xfa::mark_script_buttons(&e.cos, &mut fields.items);
                    (fields.items, fields.adopted_page_fields)
                })
                .unwrap_or_default()
        };
        // Fields the file lists only as page widgets are adopted leniently; the file says so.
        if let Some(e) = &mut editor {
            note_adopted_page_fields(&mut e.cos, adopted);
        }
        let shared_review = editor.as_ref().and_then(|e| crate::shared_review::discover_review(&e.cos));
        // Always snapshot pre-existing embedded annotations (even without `Collab.registerReview`
        // metadata) so an explicit shared-review folder override never claims foreign comments,
        // while keeping zero-annotation PDFs O(1). Deferred to Stage 2 in progressive mode.
        let shared_review_sync = if !progressive && !info.annotations.is_empty() {
            editor.as_ref().map(|e| crate::shared_review::SyncTracker::from_document(&e.cos)).unwrap_or_default()
        } else {
            Default::default()
        };
        if base_display_omits_comments && let Some(e) = &editor {
            e.cos.clear_caches();
        }
        let approx_file_size = bytes.len();
        let base_bytes = bytes.clone();
        let base_display_for_bytes = bytes.clone();
        let base_display = display.clone();
        let base_parsed = parsed.clone();
        Document {
            id: DocId(0),
            name,
            path,
            base_bytes,
            base_display_for_bytes,
            base_display,
            base_display_omits_comments,
            info,
            base_parsed,
            materialized_bytes: OnceLock::from(bytes),
            materialized_display: if base_display_omits_comments { OnceLock::new() } else { OnceLock::from(display) },
            materialized_parsed: Mutex::new(if base_display_omits_comments { None } else { Some(parsed) }),
            approx_file_size,
            comment_layers: Mutex::new(HashMap::new()),
            last_impact: EditImpact::none(),
            recent_impacts: VecDeque::new(),
            recent_impacts_base: 0,
            password: render_password,
            dirty: false,
            generation: 0,
            content_generation: 0,
            reload_generation: 0,
            read_only_reason,
            form: Arc::new(form),
            marker_scan: OnceLock::new(),
            links: OnceLock::new(),
            signatures: Arc::new(signatures),
            trust: context.trust.clone(),
            captions: context.captions.clone(),
            sig_cache,
            editor,
            config,
            js_output: Default::default(),
            js_runtime: Default::default(),
            js_zoom: 100.0,
            js_page: 0,
            live: Default::default(),
            xfa,
            xfa_template: None,
            xfa_scripts_off: false,
            xfa_exited: Default::default(),
            xfa_ran_away: Default::default(),
            fonts_stale: false,
            xfa_warnings: Vec::new(),
            edit_notices: Vec::new(),
            alpha: Default::default(),
            shared_review,
            shared_review_sync,
            review_sync_generation: 0,
            pending_review_cache: std::sync::Mutex::new(None),
            scan_complete: !progressive,
            fonts_loaded: !progressive,
            transitions_loaded: !progressive,
            sig_timestamps_scanned,
            open_scripts_pending: progressive,
            hibernated: Mutex::new(None),
        }
    }
}

/// Recover a missing page tree when the catalog leads to no pages but the renderer found pages
/// by scanning (#1656). Returns the resulting state plus whether a full rebase replaced the doc.
type CosOpenResult = Result<Result<pdfcraft_cos::Document, pdfcraft_cos::CosError>, Box<dyn std::any::Any + Send>>;
type RebasedOpenDoc = (Arc<Vec<u8>>, DocInfo, Arc<ParsedPdf>, pdfcraft_cos::Document);

fn recover_missing_page_tree(
    bytes: Arc<Vec<u8>>,
    info: DocInfo,
    raw_parsed: Arc<ParsedPdf>,
    cos: CosOpenResult,
    trust: &TrustStore,
    rebase: &dyn Fn(&pdfcraft_cos::Document) -> Result<RebasedOpenDoc, String>,
) -> (Arc<Vec<u8>>, DocInfo, Arc<ParsedPdf>, CosOpenResult, bool) {
    let Ok(Ok(cos)) = cos else {
        return (bytes, info, raw_parsed, cos, false);
    };
    if info.pages.is_empty() || pdfcraft_organize::has_any_page(&cos) {
        return (bytes, info, raw_parsed, Ok(Ok(cos)), false);
    }
    let mut work = cos.clone();
    let signed = || pdfcraft_sign::pdf::list(&cos, &bytes, trust).iter().any(|s| s.signed);
    let rebuilt = match pdfcraft_organize::recover_page_tree(&mut work) {
        Ok(n) if n > 0 && !signed() => rebase(&work).ok().filter(|(_, i, _, _)| same_pages(&i.pages, &info.pages)),
        _ => None,
    };
    match rebuilt {
        Some((b, i, p, mut c)) => {
            c.note_repair(format!("the page tree is missing; its {} pages were found by scanning the file", i.pages.len()));
            (b, i, p, Ok(Ok(c)), true)
        }
        None => (bytes, info, raw_parsed, Ok(Ok(cos)), false),
    }
}

type InspectedOpen = ((DocInfo, Arc<ParsedPdf>), Option<String>);

/// Inspect `bytes` reusing an already-opened `cos` and recovering the R2–R4 user password upfront
/// when `cos` authenticated with an owner password, avoiding a wasted `WrongPassword` retry pass.
fn inspect_opening(
    bytes: &Arc<Vec<u8>>,
    cos: Option<&pdfcraft_cos::Document>,
    password: Option<&str>,
    options: &InspectOptions,
) -> Result<InspectedOpen, OpenError> {
    let recovered_pw = password.and_then(|_| cos.and_then(recovered_render_password));
    let initial_pw = recovered_pw.as_deref().or(password);
    match inspect_with_cos(bytes.clone(), cos, initial_pw, options, None) {
        Ok(pair) => Ok((pair, initial_pw.map(str::to_owned))),
        Err(OpenError::WrongPassword) if recovered_pw.is_some() => {
            Ok((inspect_with_cos(bytes.clone(), cos, password, options, None)?, password.map(str::to_owned)))
        }
        Err(OpenError::WrongPassword) => {
            let user = cos.and_then(recovered_render_password).ok_or(OpenError::WrongPassword)?;
            Ok((inspect_with_cos(bytes.clone(), cos, Some(&user), options, None)?, Some(user)))
        }
        Err(e) => Err(e),
    }
}

/// Complete full structure inspection synchronously when [`OpenMode::Progressive`] opened a
/// document at or below [`PROGRESSIVE_PAGE_THRESHOLD`] pages or an XFA form.
fn finish_full_structure_sync(info: &mut DocInfo, bytes: &Arc<Vec<u8>>, cos: Option<&pdfcraft_cos::Document>, password: Option<&str>) {
    match inspect_structure_full(bytes, cos, password, &info.pages, &InspectOptions::full()) {
        Ok(mut full) => {
            full.file_size = info.file_size;
            full.pdf_version = std::mem::take(&mut info.pdf_version);
            for warning in std::mem::take(&mut info.warnings) {
                if !full.warnings.contains(&warning) {
                    full.warnings.push(warning);
                }
            }
            *info = full;
        }
        Err(e) => {
            let warning = format!("Some document structure (bookmarks, comments, fields) could not be read: {e}");
            if !info.warnings.contains(&warning) {
                info.warnings.push(warning);
            }
        }
    }
}

fn signature_source<'a>(editor: &'a Editor, bytes: &'a [u8]) -> (&'a pdfcraft_cos::Document, &'a [u8]) {
    match &editor.as_opened {
        Some(o) if !editor.cos.is_modified() && Arc::ptr_eq(editor.cos.bytes(), &editor.saved) => (&o.cos, &o.bytes),
        _ => (&editor.cos, bytes),
    }
}

/// Stage 1 signature discovery: skip the full-object standalone-timestamp scan when catalog and
/// AcroForm hints indicate no signatures or timestamps, deferring that scan to Stage 2.
fn stage1_signatures(editor: &Editor, bytes: &[u8], trust: &TrustStore, sig_cache: &pdfcraft_sign::DigestCache) -> (Vec<SignatureInfo>, bool) {
    let (sig_cos, sig_bytes) = signature_source(editor, bytes);
    if !pdfcraft_sign::pdf::has_signature_or_timestamp_hints(sig_cos) {
        return (Vec::new(), false);
    }
    let (mut sigs, field_values) = pdfcraft_sign::pdf::list_fields_cached(sig_cos, sig_bytes, trust, sig_cache);
    let stamps = pdfcraft_sign::pdf::list_standalone_timestamps_cached(sig_cos, sig_bytes, trust, sig_cache, &field_values);
    insert_standalone_timestamps(&mut sigs, stamps);
    (sigs, true)
}

/// Merge standalone document timestamps into `sigs` ahead of any trailing `UnreadFields` row,
/// matching [`pdfcraft_sign::pdf::list_cached`] ordering.
fn insert_standalone_timestamps(sigs: &mut Vec<SignatureInfo>, stamps: Vec<SignatureInfo>) {
    if stamps.is_empty() {
        return;
    }
    let has_unread_tail = sigs.last().is_some_and(|s| s.field == "UnreadFields" && !s.doc_timestamp);
    if has_unread_tail {
        let tail = sigs.pop();
        sigs.extend(stamps);
        if let Some(unread) = tail {
            sigs.push(unread);
        }
    } else {
        sigs.extend(stamps);
    }
}

/// Stage 1 display copy builder for progressive opens: avoid walking every page for missing
/// annotation or field appearances (deferred to Stage 2), drawing only signature status layers
/// when present.
fn stage1_display_bytes(
    editor: Option<&mut Editor>,
    bytes: &Arc<Vec<u8>>,
    signatures: &mut [SignatureInfo],
    captions: &StatusCaptions,
) -> Arc<Vec<u8>> {
    for sig in signatures.iter_mut() {
        sig.verdict_shown = false;
    }
    let Some(e) = editor else { return bytes.clone() };
    if signatures.is_empty() || !pdfcraft_sign::has_status_layers(&e.cos, signatures) {
        return bytes.clone();
    }
    let mut display = e.cos.clone();
    if !pdfcraft_sign::show_status_layers(&mut display, signatures, captions) {
        return bytes.clone();
    }
    crate::document::write_display_copy(e, bytes, &display, signatures)
}

fn note_adopted_page_fields(cos: &mut pdfcraft_cos::Document, adopted: usize) {
    if adopted == 0 {
        return;
    }
    let line = if adopted == 1 {
        "the form's /Fields list omits 1 field; it was read from the page annotations".to_string()
    } else {
        format!("the form's /Fields list omits {adopted} fields; they were read from the page annotations")
    };
    if !cos.repair_log().contains(&line) {
        cos.note_repair(line);
    }
}

struct DeferredDisplayArgs<'a> {
    cos: &'a pdfcraft_cos::Document,
    captions: &'a StatusCaptions,
    stage1_had_custom_display: bool,
    signatures_changed: bool,
}

struct DeferredDisplayOutcome {
    display_copy: Option<Arc<Vec<u8>>>,
    repair_note: Option<String>,
    signatures_updated: bool,
}

fn write_deferred_display(display: &pdfcraft_cos::Document, signatures: &mut [SignatureInfo]) -> DeferredDisplayOutcome {
    match write_incremental(display, &SaveOptions::default()) {
        Ok(written) => DeferredDisplayOutcome { display_copy: Some(Arc::new(written)), repair_note: None, signatures_updated: true },
        Err(err) => {
            for sig in signatures.iter_mut() {
                sig.verdict_shown = false;
            }
            DeferredDisplayOutcome {
                display_copy: None,
                repair_note: Some(format!("the display copy could not be written, so pages show the file as stored ({err})")),
                signatures_updated: true,
            }
        }
    }
}

fn build_deferred_display_copy(
    args: &DeferredDisplayArgs<'_>,
    signatures: &mut [SignatureInfo],
    appearances: &mut crate::AppearanceCache,
    field_appearances: &mut pdfcraft_forms::FieldAppearanceCache,
) -> DeferredDisplayOutcome {
    let fields = pdfcraft_forms::with_field_appearances_cached(args.cos, field_appearances);
    let has_sig_layers = !signatures.is_empty() && pdfcraft_sign::has_status_layers(args.cos, signatures);
    if fields.is_none() && ((args.stage1_had_custom_display && !args.signatures_changed) || !has_sig_layers) {
        return DeferredDisplayOutcome { display_copy: None, repair_note: None, signatures_updated: false };
    }
    let comments = pdfcraft_annot::with_missing_appearances_cached(args.cos, appearances);
    let fields = if comments.is_some() {
        pdfcraft_forms::with_field_appearances_cached(comments.as_ref().unwrap_or(args.cos), field_appearances)
    } else {
        fields
    };
    if let Some(mut display) = fields.or(comments) {
        for sig in signatures.iter_mut() {
            sig.verdict_shown = false;
        }
        let _ = pdfcraft_sign::show_status_layers(&mut display, signatures, args.captions);
        return write_deferred_display(&display, signatures);
    }
    if (args.stage1_had_custom_display && !args.signatures_changed) || !has_sig_layers {
        return DeferredDisplayOutcome { display_copy: None, repair_note: None, signatures_updated: false };
    }
    for sig in signatures.iter_mut() {
        sig.verdict_shown = false;
    }
    let mut display = args.cos.clone();
    if !pdfcraft_sign::show_status_layers(&mut display, signatures, args.captions) {
        return DeferredDisplayOutcome { display_copy: None, repair_note: None, signatures_updated: false };
    }
    write_deferred_display(&display, signatures)
}

fn apply_background_structure(doc: &mut Document, structure: Result<DocInfo, String>) {
    match structure {
        Ok(full) => {
            doc.info.annotations = full.annotations;
            doc.info.fields = full.fields;
            doc.info.links = full.links;
            doc.info.attachments = full.attachments;
            doc.info.portfolio = full.portfolio;
            doc.info.has_javascript |= full.has_javascript;
            for warning in full.warnings {
                if !doc.info.warnings.contains(&warning) {
                    doc.info.warnings.push(warning);
                }
            }
        }
        Err(e) => {
            let warning = format!("Some document structure (bookmarks, comments, fields) could not be read: {e}");
            if !doc.info.warnings.contains(&warning) {
                doc.info.warnings.push(warning);
            }
        }
    }
}

struct BackgroundDisplayUpdate {
    signatures: Option<Vec<SignatureInfo>>,
    display_copy: Option<Arc<Vec<u8>>>,
    display_repair_note: Option<String>,
    appearances: Option<crate::AppearanceCache>,
    field_appearances: Option<pdfcraft_forms::FieldAppearanceCache>,
    trust: Arc<TrustStore>,
    captions: Arc<StatusCaptions>,
}

fn install_appearance_caches(
    editor: Option<&mut Editor>,
    appearances: Option<crate::AppearanceCache>,
    field_appearances: Option<pdfcraft_forms::FieldAppearanceCache>,
) {
    let Some(editor) = editor else { return };
    if let Some(appearances) = appearances {
        *editor.appearances.lock() = appearances;
    }
    if let Some(field_appearances) = field_appearances {
        *editor.field_appearances.lock() = field_appearances;
    }
}

fn apply_background_display(runtime: &pdfcraft_render::RenderRuntime, doc: &mut Document, update: BackgroundDisplayUpdate) -> bool {
    let mut display_changed = false;
    if let Some(sigs) = update.signatures {
        doc.signatures = Arc::new(sigs);
    }
    if !doc.signatures.iter().any(|s| s.signed)
        && let Some(editor) = doc.editor.as_mut()
    {
        editor.as_opened = None;
    }
    if let Some(note) = update.display_repair_note
        && let Some(editor) = doc.editor.as_mut()
        && !editor.cos.repair_log().contains(&note)
    {
        editor.cos.note_repair(note);
    }
    if let Some(next_display) = update.display_copy {
        install_appearance_caches(doc.editor.as_mut(), update.appearances, update.field_appearances);
        let next_parsed = ParsedPdfHandle::deferred(next_display.clone(), doc.password.as_deref().map(Arc::from));
        doc.reset_all_caches_for_new_base(runtime, doc.base_bytes.clone(), next_display, next_parsed);
        display_changed = true;
    }
    if !doc.signatures.is_empty() {
        let prev_display = doc.base_display.clone();
        if !Arc::ptr_eq(&update.trust, &doc.trust) {
            Session::revalidate(runtime, doc, doc.trust.clone());
        } else if *update.captions != *doc.captions {
            Session::draw_captions(runtime, doc, doc.captions.clone());
        }
        display_changed |= !Arc::ptr_eq(&prev_display, &doc.base_display);
    }
    display_changed
}

#[cfg(test)]
mod progressive_tests {
    use std::sync::Arc;

    use super::{BackgroundScanInput, BackgroundScanResult, OpenMode, PROGRESSIVE_PAGE_THRESHOLD, execute_background_scan};
    use crate::{Edit, NewAnnotation, NewField, NoteIcon, Session, Shape, Style, Transition, TransitionSpec, commands};

    fn large_progressive_fixture() -> Arc<Vec<u8>> {
        let pages = PROGRESSIVE_PAGE_THRESHOLD + 6;
        let late_page = pages - 2;
        let mut session = Session::new().with_clock(|| 1_700_000_000);
        let id = session.open("large.pdf", None, Arc::new(crate::tests::fixture(pages)), None).unwrap();
        let note_shape = Shape::Note { at: [40.0, 200.0], icon: NoteIcon::Comment };
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: 0,
                    style: Style::default_for(&note_shape),
                    shape: note_shape.clone(),
                    contents: "Early note".into(),
                    author: "Ada".into(),
                }),
            )
            .unwrap();
        session
            .apply(
                id,
                Edit::AddAnnotation(NewAnnotation {
                    page: late_page,
                    style: Style::default_for(&note_shape),
                    shape: note_shape,
                    contents: "Late note".into(),
                    author: "Ada".into(),
                }),
            )
            .unwrap();
        session
            .apply(
                id,
                Edit::AddField {
                    page: late_page,
                    rect: [20.0, 20.0, 140.0, 42.0],
                    kind: NewField::Text { multiline: false },
                    name: Some("late_field".into()),
                },
            )
            .unwrap();
        session
            .apply(
                id,
                Edit::SetTransition {
                    pages: vec![late_page],
                    spec: TransitionSpec { transition: Some(Transition::new("Fade")), display: Some(2.0) },
                },
            )
            .unwrap();
        session.save_full_bytes(id).unwrap()
    }

    fn assert_stage1_progressive_invariants(
        session: &Session,
        prog_id: crate::DocId,
        pages: usize,
        late_page: usize,
    ) -> (pdfcraft_render::PdfId, u64, u64, Arc<Vec<u8>>) {
        let doc = session.get(prog_id).unwrap();
        assert!(!doc.is_scan_complete());
        assert!(doc.needs_background_scan());
        assert!(!doc.fonts_loaded());
        assert!(!doc.transitions_loaded());
        assert_eq!(doc.info.pages.len(), pages);
        assert!(doc.info.annotations.iter().any(|a| a.page == 0));
        assert!(!doc.info.annotations.iter().any(|a| a.page == late_page));
        assert!(doc.form.is_empty());
        assert!(doc.info.fonts.is_empty());
        assert!(doc.info.transitions.is_empty());
        assert!(doc.cached_marks().is_none());
        let snap = (doc.base_parsed().id(), doc.content_generation(), doc.edit_generation(), doc.working_bytes());
        let remove_wm = commands::command("edit.watermark.remove").unwrap();
        assert!(!commands::is_enabled(remove_wm, session, Some(prog_id)));
        assert!(session.get(prog_id).unwrap().cached_marks().is_none(), "Marks check must not trigger scan_markers in Stage 1");
        snap
    }

    #[test]
    fn progressive_open_and_background_scan_match_complete_open() {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<BackgroundScanInput>();
        assert_send_static::<BackgroundScanResult>();

        let pdf = large_progressive_fixture();
        let pages = PROGRESSIVE_PAGE_THRESHOLD + 6;
        let late_page = pages - 2;

        let mut session = Session::new().with_clock(|| 1_700_000_000);
        let complete_id = session.open("complete.pdf", None, pdf.clone(), None).unwrap();
        let prepared = session.open_context().with_mode(OpenMode::Progressive).prepare_open("progressive.pdf", None, pdf.clone(), None).unwrap();
        let prog_id = session.commit_open(prepared);

        // Stage 1 invariants: incomplete scan, lazy fonts/transitions, window-only annotations,
        // empty upfront form, and Marks command check never triggers a full marker scan.
        let (base_parsed_id, content_gen_before, edit_gen_before, base_bytes) =
            assert_stage1_progressive_invariants(&session, prog_id, pages, late_page);

        // Stage 2 background scan hydrates off-screen pages without bumping content_generation.
        let input = session.prepare_background_scan(prog_id).expect("progressive doc needs Stage 2");
        assert_eq!(input.doc_id(), prog_id);
        assert!(Arc::ptr_eq(input.bytes(), &base_bytes));
        let result = execute_background_scan(input);
        assert_eq!(result.doc_id(), prog_id);
        assert!(session.commit_background_scan(result));
        assert!(session.prepare_background_scan(prog_id).is_none());

        let complete = session.get(complete_id).unwrap();
        let prog = session.get(prog_id).unwrap();
        assert!(prog.is_scan_complete());
        assert!(!prog.needs_background_scan());
        assert_eq!(prog.content_generation(), content_gen_before, "Stage 2 must keep raster caches warm");
        assert_eq!(prog.edit_generation(), edit_gen_before + 1);
        assert_eq!(prog.base_parsed().id(), base_parsed_id, "clean unsigned doc keeps base_parsed warm");
        assert_eq!(prog.info.annotations.len(), complete.info.annotations.len());
        assert!(prog.info.annotations.iter().any(|a| a.page == late_page));
        assert_eq!(prog.info.fields.len(), complete.info.fields.len());
        assert_eq!(prog.form.len(), complete.form.len());
        assert_eq!(prog.form[0].name, "late_field");
        assert_eq!(prog.info.links.len(), complete.info.links.len());
        assert_eq!(prog.signatures.len(), complete.signatures.len());
        assert_eq!(prog.shared_review_sync(), complete.shared_review_sync());
        assert!(!prog.fonts_loaded(), "fonts stay lazy across Stage 2");
        assert!(!prog.transitions_loaded(), "transitions stay lazy across Stage 2");

        // Documents at or below the threshold complete synchronously even in Progressive mode.
        let small = session
            .open_context()
            .with_mode(OpenMode::Progressive)
            .prepare_open("small.pdf", None, Arc::new(crate::tests::fixture(4)), None)
            .unwrap();
        let small_id = session.commit_open(small);
        let small_doc = session.get(small_id).unwrap();
        assert!(small_doc.is_scan_complete());
        assert!(small_doc.fonts_loaded());
        assert!(small_doc.transitions_loaded());
    }

    #[test]
    fn commit_background_scan_rejects_stale_generation() {
        let pdf = large_progressive_fixture();
        let mut session = Session::new().with_clock(|| 1_700_000_000);

        // 1. Rejected after reload bumps reload_generation.
        let prep_a = session.open_context().with_mode(OpenMode::Progressive).prepare_open("a.pdf", None, pdf.clone(), None).unwrap();
        let id_a = session.commit_open(prep_a);
        let stale_reload = execute_background_scan(session.prepare_background_scan(id_a).unwrap());
        session.reload(id_a, pdf.clone()).unwrap();
        assert!(!session.commit_background_scan(stale_reload));

        // 2. Rejected after an edit triggers the ensure_scan_complete barrier and bumps content_generation.
        let prep_b = session.open_context().with_mode(OpenMode::Progressive).prepare_open("b.pdf", None, pdf.clone(), None).unwrap();
        let id_b = session.commit_open(prep_b);
        let stale_edit = execute_background_scan(session.prepare_background_scan(id_b).unwrap());
        session.apply(id_b, Edit::RotatePages { pages: vec![0], degrees: 90 }).unwrap();
        assert!(session.get(id_b).unwrap().is_scan_complete());
        assert!(!session.commit_background_scan(stale_edit));

        // 3. Rejected when content_generation advances even while scan_complete is still false.
        let prep_c = session.open_context().with_mode(OpenMode::Progressive).prepare_open("c.pdf", None, pdf, None).unwrap();
        let id_c = session.commit_open(prep_c);
        let stale_gen = execute_background_scan(session.prepare_background_scan(id_c).unwrap());
        session.doc_mut(id_c).unwrap().content_generation += 1;
        assert!(!session.commit_background_scan(stale_gen));
        assert!(!session.get(id_c).unwrap().is_scan_complete());
    }

    #[test]
    fn ensure_fonts_and_transitions_load_lazily() {
        let pdf = large_progressive_fixture();
        let late_page = PROGRESSIVE_PAGE_THRESHOLD + 4;
        let mut session = Session::new().with_clock(|| 1_700_000_000);
        let prepared = session.open_context().with_mode(OpenMode::Progressive).prepare_open("lazy.pdf", None, pdf, None).unwrap();
        let id = session.commit_open(prepared);

        {
            let doc = session.get(id).unwrap();
            assert!(!doc.fonts_loaded());
            assert!(doc.info.fonts.is_empty());
            assert!(!doc.transitions_loaded());
            assert!(doc.info.transitions.is_empty());
        }

        session.ensure_fonts_loaded(id);
        {
            let doc = session.get(id).unwrap();
            assert!(doc.fonts_loaded());
            assert!(doc.info.fonts.iter().any(|f| f.name.contains("Helvetica")));
            assert!(!doc.transitions_loaded());
            assert!(doc.info.transitions.is_empty());
        }

        session.ensure_transitions_loaded(id);
        {
            let doc = session.get(id).unwrap();
            assert!(doc.transitions_loaded());
            assert_eq!(doc.info.transitions.len(), 1);
            assert_eq!(doc.info.transitions[0].page, late_page);
        }

        // Finishing Stage 2 afterwards preserves the already-loaded fonts and transitions.
        session.ensure_scan_complete(id);
        let doc = session.get(id).unwrap();
        assert!(doc.is_scan_complete());
        assert!(doc.fonts_loaded());
        assert!(doc.info.fonts.iter().any(|f| f.name.contains("Helvetica")));
        assert!(doc.transitions_loaded());
        assert_eq!(doc.info.transitions.len(), 1);
    }
}
