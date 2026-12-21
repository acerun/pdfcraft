//! The session: the open documents and the operations on them.

use std::sync::{Arc, OnceLock};

use pdfcraft_cos::{SaveOptions, write_full, write_incremental};
use pdfcraft_render::{
    InspectOptions, LayerOp, OpenError, ParsedPdfHandle, ReadingColors, RenderCancel, RenderConfig, RenderPriority, RenderRuntime, inspect_with_cos,
};

#[cfg(test)]
use crate::check_refresh_panic;
use crate::edit::{EditCtx, check_permission, run_edit};
use crate::history::{Keys, MAX_UNDO, Scope, Snapshot, keys_after, scope_of, uses_scripts};
use crate::{
    BookmarkPage, BookmarkRow, CombineSource, Combined, DataFormat, DocId, Document, Edit, EditError, EditImpact, Hairlines, HairlinesFixed, Hidden,
    ImagePage, ImageResolution, LOW_RESOLUTION_PRINT_DPI, Label, ObjectKind, OptimizeReport, RecoverySnapshot, Shape, SignOptions, SourceKind,
    SplitPart, StatusCaptions, SummarySort, TouchedPages, TrustStore, XFA_REMOVED_PREFIX, XFA_SCRIPTS_OFF, apply_layer_state, carry_verdict_marks,
    check_reopens, comment_list, comment_summary, decode_text, display_bytes, editor_signatures, fill_missing_info_fields, guard, info_fields, js,
    local_utc_offset, note_warnings, office_to_pdf, open_source, open_source_with, optimize, outline_rows, parse_ymd, print, print_layer_states,
    print_raster, scan_colours, set_default_layer_state, shown_under_redactions, source_kind, sync_xfa_state, undrawn_notices, use_layer_choices,
    writable, xfa, xfa_sync_datasets,
};

mod editing;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use editing::{BegunEdit, run_checked_edit};
mod files;
mod save;
pub use save::{PreparedSave, RecoveryJobInput, SaveJobInput};
mod view;

pub struct Session {
    pub(crate) docs: Vec<Document>,
    pub(crate) next_id: u64,
    /// Shared rendering runtime for all open documents (lazily starts workers on first render).
    pub(crate) render_runtime: Arc<RenderRuntime>,
    /// Seconds since the Unix epoch, injected so saves are deterministic in tests.
    clock: Option<fn() -> i64>,
    /// Seconds to add to UTC for local time, read from whoever knows the zone (a browser, say).
    /// Separate from `clock` on purpose: `clock` alone is the test shortcut that takes the
    /// injected time AS local time and zeroes the zone, so injecting only it leaves either the
    /// local dates or the UTC ones wrong by the zone's offset.
    utc_offset: Option<fn() -> i64>,
    /// What is trusted for signing: the user's certificates (Acrobat: Trusted Certificates) and the
    /// trust lists they loaded.
    pub(crate) trust: Arc<TrustStore>,
    /// The words signature status layers are drawn with, in the interface language.
    pub(crate) captions: Arc<StatusCaptions>,
    /// How often every open document's signatures were validated again after a trust change.
    #[cfg(test)]
    pub(crate) revalidations: usize,
    /// Preferences ▸ JavaScript ▸ Enable Acrobat JavaScript, inverted (on by default).
    pub(crate) js_off: bool,
    /// Preferences ▸ Date format, when not the default (see [`dates`]).
    pub(crate) date_format: Option<String>,
    /// Preferences ▸ Date format ▸ Language, when not following the interface language.
    pub(crate) date_language: Option<String>,
    /// Highlight fields, as the viewer shows it: what forms' scripts read as
    /// `app.runtimeHighlight` (off by default, as in a session without a viewer).
    pub(crate) field_highlight: bool,
    /// What the XFA scripts' time limits are multiplied by (`None`: 1); see
    /// [`Session::with_xfa_time_scale`].
    pub(crate) xfa_time_scale: Option<u32>,
    /// The answers the next XFA event takes for its message boxes, set by the caller running it
    /// (`js_run`'s answers, an app's button click) and taken by that event's edit.
    pub(crate) xfa_answers: Option<crate::xfa::XfaAnswers>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            docs: Vec::new(),
            next_id: 0,
            render_runtime: RenderRuntime::new(),
            clock: None,
            utc_offset: None,
            trust: Arc::default(),
            captions: Arc::default(),
            #[cfg(test)]
            revalidations: 0,
            js_off: false,
            date_format: None,
            date_language: None,
            field_highlight: false,
            xfa_time_scale: None,
            xfa_answers: None,
        }
    }
}

impl Session {
    /// Borrow document `id` mutably alongside the session's shared render runtime.
    pub(crate) fn doc_and_runtime_mut(&mut self, id: DocId) -> Result<(&mut Document, &RenderRuntime), EditError> {
        let _ = self.wake_document(id);
        let doc = self.docs.iter_mut().find(|d| d.id == id).ok_or(EditError::NoDocument)?;
        Ok((doc, &self.render_runtime))
    }

    /// Populate [`pdfcraft_render::DocInfo::fonts`] on demand when a progressive open skipped
    /// font scanning or content edits marked the cached list stale. Uses the already-open COS
    /// graph directly without re-opening or re-parsing the file.
    pub fn ensure_fonts_loaded(&mut self, id: DocId) {
        if !self.docs.iter().any(|d| d.id == id && (!d.fonts_loaded || d.fonts_stale)) {
            return;
        }
        let _ = self.wake_document(id);
        let Some(doc) = self.docs.iter_mut().find(|d| d.id == id && (!d.fonts_loaded || d.fonts_stale)) else {
            return;
        };
        if let Some(editor) = doc.editor.as_ref()
            && (!editor.cos.base_structure_repaired() || editor.cos.rebuilt_unlinked_update())
        {
            doc.info.fonts = pdfcraft_render::inspect_fonts_from_cos(&editor.cos);
            editor.cos.clear_caches();
        } else if let Ok(info) = pdfcraft_render::inspect(doc.working_bytes(), doc.password.as_deref()) {
            doc.info.fonts = info.fonts;
        }
        doc.fonts_loaded = true;
        doc.fonts_stale = false;
    }

    /// Populate [`pdfcraft_render::DocInfo::transitions`] on demand when a progressive open
    /// skipped page transition scanning. Uses the already-open COS graph directly.
    pub fn ensure_transitions_loaded(&mut self, id: DocId) {
        if !self.docs.iter().any(|d| d.id == id && !d.transitions_loaded) {
            return;
        }
        let _ = self.wake_document(id);
        let Some(doc) = self.docs.iter_mut().find(|d| d.id == id && !d.transitions_loaded) else {
            return;
        };
        if let Some(editor) = doc.editor.as_ref()
            && (!editor.cos.base_structure_repaired() || editor.cos.rebuilt_unlinked_update())
        {
            doc.info.transitions = pdfcraft_render::inspect_transitions_from_cos(&editor.cos);
            editor.cos.clear_caches();
        } else if let Ok(info) = pdfcraft_render::inspect(doc.working_bytes(), doc.password.as_deref()) {
            doc.info.transitions = info.transitions;
        }
        doc.transitions_loaded = true;
    }
}
