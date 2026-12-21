use super::PdfCraftApp;

use craft::ui::runtime::frame::FrameInput;
use craft::ui::shell::embed;

impl PdfCraftApp {
    /// The app's part of [`eframe::App::raw_input_hook`], before egui reads the frame's input:
    /// the runtime hands over what it gathered since the last frame (the commands fired) and takes this frame's root values,
    /// command states and host. eframe calls the hook once per frame, before the first pass, so
    /// a second pass of the same frame runs on what this call set and fires nothing twice.
    pub(super) fn prepare_raw_input(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // The find bar's field takes the first Escape to clear itself, and the runtime drops the event before
        // the bar is drawn. Note it here, ahead of both, so the bar can close in the same press (#9254).
        let escape = raw.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Escape, pressed: true, .. }));
        crate::canvas::note_escape(ctx, escape);
        // The toolkit gives the undecorated window its caption back whenever it changes the window's flags (maximize,
        // restore, ...): take it off again before the frame is laid out.
        #[cfg(target_os = "windows")]
        if let Some(window_frame) = self.window_frame.as_mut() {
            window_frame();
        }
        // Preferences and the control channel only change `title_bar_choice`; the window follows on the
        // next frame. Asking the policy again when nothing changed would re-read the platform each frame.
        if self.applied_title_bar != Some(self.title_bar_choice) {
            self.applied_title_bar = Some(self.title_bar_choice);
            self.set_title_bar_choice(ctx, self.title_bar_choice);
        }
        self.control_before_input(ctx);
        let typing_refused = std::mem::take(&mut self.typing_refused);
        embed::before_input(ctx, |output| {
            for fired in &output.fired {
                // A key pressed with typing the field refused (⌘S right after Enter) goes with the refusal.
                if typing_refused && fired.source == craft::ui::runtime::commands::FireSource::Key {
                    continue;
                }
                self.run_fired(ctx, fired);
            }
            for declined in &output.declined {
                self.run_declined(declined);
            }
            self.sync_host_locale();
            let commands = crate::commands::catalog::command_input(self, ctx, !output.fired.is_empty());
            FrameInput::new(self.root_env(ctx)).commands(commands).host(self.host.clone())
        });
        self.last_frame_active = self.active_ids().map(|(_, id)| id);
        self.maintain_tab_memory(ctx);
    }

    fn visible_tab_indices(&self) -> Vec<usize> {
        let mut visible = Vec::with_capacity(2);
        if let Some(i) = self.pane_front(crate::panes::Place::Main) {
            visible.push(i);
        }
        if self.panes.split.is_some()
            && let Some(i) = self.pane_front(crate::panes::Place::Second)
            && !visible.contains(&i)
        {
            visible.push(i);
        }
        visible
    }

    /// Releases GPU/UI texture stores, cached layouts, and view memory for any closed tabs and
    /// trims or purges shared thumbnail caches when no longer needed.
    pub(crate) fn flush_closed_views(&mut self, ctx: &egui::Context) {
        let had_closed = !self.pending_view_cleanup.is_empty();
        let closed = std::mem::take(&mut self.pending_view_cleanup);
        let mut any_doc_closed = false;
        for item in closed {
            any_doc_closed |= item.doc_closed;
            if let Some(owner) = item.page_view_owner {
                craft::pages::ui::PageView::remove_in_context(ctx, owner, item.page_view_canvas_id);
            } else if let Some(cid) = item.page_view_canvas_id {
                craft::pages::ui::PageView::remove_in_context(ctx, cid, Some(cid));
            }
        }
        let visible = self.visible_tab_indices();
        let pages_front = self.dock.layout().panel_state(&crate::side_panels::PanelId::Pages) == craft::behavior::dock::PanelState::Front;
        let organize_visible = visible.iter().any(|&i| self.views.get(i).is_some_and(|v| v.organize));
        let pages_active = !self.views.is_empty() && (pages_front || organize_visible);
        if pages_active {
            self.page_thumbs_live = true;
            if any_doc_closed {
                let max_pages = self.views.iter().filter_map(|v| self.session.get(v.id)).map(|d| d.info.pages.len()).max().unwrap_or(0);
                craft::pages::ui::PageThumbnails::retain_pages(ctx, max_pages);
            }
        } else if self.page_thumbs_live || had_closed {
            self.page_thumbs_live = false;
            craft::pages::ui::PageThumbnails::remove_in_context(ctx);
        }
        if self.ocr_verify.open {
            self.ocr_thumbs_live = true;
        } else if self.ocr_thumbs_live || had_closed {
            self.ocr_thumbs_live = false;
            crate::workflows::ocr_verify::source::purge_textures(ctx);
        }
        if had_closed && self.views.is_empty() && !craft::ui::fonts::on_demand_registered(ctx).is_empty() {
            crate::fonts::ui_fonts(crate::i18n::Lang::from_pref(&self.language)).install(ctx);
        }
        if had_closed {
            // Ensure one follow-up frame submits `textures_delta.free` so the GPU backend retires
            // closed-tab textures immediately even when the window is otherwise idle.
            ctx.request_repaint();
        }
    }

    fn trim_background_view(ctx: &egui::Context, view: &mut crate::canvas::DocView) {
        if let Some(owner) = view.page_view_owner {
            craft::pages::ui::PageView::trim_background(ctx, owner, view.page_view_canvas_id, Some(view.current()));
        }
        view.base_rasters.clear();
        view.session.texts.clear();
        view.session.text_links.clear();
        view.search_coord.invalidate_all();
        view.search_cache = None;
        view.comments_cache = None;
        view.bookmarks_cache = None;
        view.bookmarks_follow_index = None;
        view.ui_index.invalidate();
        view.background_trimmed = true;
    }

    /// Keeps visible tab(s) awake while trimming textures/caches for non-visible tabs and
    /// cold-hibernating clean local background documents.
    pub(crate) fn maintain_tab_memory(&mut self, ctx: &egui::Context) {
        self.flush_closed_views(ctx);
        let visible_tabs = self.visible_tab_indices();
        let mut visible_docs = Vec::with_capacity(visible_tabs.len());
        for &idx in &visible_tabs {
            if let Some(id) = self.views.get(idx).map(|v| v.id)
                && !visible_docs.contains(&id)
            {
                visible_docs.push(id);
            }
        }
        for &id in &visible_docs {
            if let Err(err) = self.session.wake_document(id) {
                log::warn!("failed to wake hibernated document: {err}");
                self.notify_error(err);
            }
        }
        let mut focused_docs = Vec::new();
        let mut newly_bg_docs = Vec::new();
        for (idx, view) in self.views.iter_mut().enumerate() {
            if visible_tabs.contains(&idx) {
                continue;
            }
            if view.session.forms.focus.is_some() && !focused_docs.contains(&view.id) {
                focused_docs.push(view.id);
            }
            if !view.background_trimmed {
                Self::trim_background_view(ctx, view);
                ctx.request_repaint();
                if !newly_bg_docs.contains(&view.id) {
                    newly_bg_docs.push(view.id);
                }
            }
        }
        let bg_doc_ids: Vec<pdfcraft_engine::DocId> = self
            .session
            .docs()
            .iter()
            .filter(|d| !visible_docs.contains(&d.id) && !self.ocr_verify.holds_reading_of(d.id) && !d.is_hibernated())
            .map(|d| d.id)
            .collect();
        for id in bg_doc_ids {
            #[cfg(not(target_arch = "wasm32"))]
            if self.doc_scans.contains(&id) {
                continue;
            }
            if !focused_docs.contains(&id) && self.session.hibernate_document(id) {
                continue;
            }
            if newly_bg_docs.contains(&id) {
                self.session.trim_background_document(id);
            }
        }
    }

    fn sync_host_locale(&mut self) {
        let Some(catalogs) = self.host.i18n() else { return };
        let language = crate::i18n::Lang::from_pref(&self.language);
        let date_language = self.session.date_language().unwrap_or(language.code());
        if self.host_date_language.as_deref() != Some(date_language) {
            catalogs.set_dates(craft_i18n::DateFormat::new(&craft_i18n::Region::from_tag(date_language)));
            self.host_date_language = Some(date_language.to_string());
        }
        let lang = catalogs.from_code(language.code()).unwrap_or(craft_i18n::Lang::EN);
        if self.host.lang() != lang {
            self.host = std::sync::Arc::new(self.host.with_lang(lang));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PdfCraftApp {
    /// Submits a background Stage-2 hydration scan for `id` if the document opened progressively,
    /// computing the file's content digest off-thread for [`Self::watch`] when `path` is present.
    pub(crate) fn maybe_start_background_scan(
        &mut self,
        id: pdfcraft_engine::DocId,
        path: Option<&str>,
        stamp: Option<craft::platform::watch::FileStamp>,
    ) {
        if !self.session.get(id).is_some_and(pdfcraft_engine::Document::needs_background_scan) {
            return;
        }
        let Some(input) = self.session.prepare_background_scan(id) else {
            return;
        };
        let watch_target = path.and_then(|p| {
            let saved_bytes = std::sync::Arc::downgrade(&self.session.get(id)?.saved_bytes());
            Some((std::path::PathBuf::from(p), stamp, saved_bytes))
        });
        self.doc_scans.submit(id, craft::host::queue::Priority::BACKGROUND, move |cancel| {
            if cancel.is_cancelled() {
                return crate::DocScanOutcome { result: None, watch_info: None };
            }
            let digest_bytes = watch_target.as_ref().map(|_| std::sync::Arc::clone(input.bytes()));
            let Ok(result) = pdfcraft_engine::guard(|| pdfcraft_engine::execute_background_scan(input)) else {
                return crate::DocScanOutcome { result: None, watch_info: None };
            };
            if cancel.is_cancelled() {
                return crate::DocScanOutcome { result: None, watch_info: None };
            }
            let watch_info = watch_target.zip(digest_bytes).map(|((path, stamp, saved_bytes), bytes)| {
                let digest = craft::platform::watch::content_digest(bytes.as_slice());
                crate::ScanWatchInfo { path, stamp, digest, saved_bytes }
            });
            crate::DocScanOutcome { result: Some(result), watch_info }
        });
    }

    /// Drains completed Stage-2 background scans from [`Self::doc_scans`] and commits them on the
    /// UI thread without invalidating page rasters.
    pub(crate) fn poll_doc_scans(&mut self, ctx: &egui::Context) {
        let mut any_committed = false;
        while let Some(finished) = self.doc_scans.try_recv() {
            let Some(result) = finished.result.result else {
                continue;
            };
            let id = result.doc_id();
            if !self.session.commit_background_scan(result) {
                continue;
            }
            any_committed = true;
            self.refresh_views_after_background_scan(id);
            self.record_scan_watch_digest(id, finished.result.watch_info);
            if self.session.get(id).is_some_and(|doc| doc.shared_review().is_some()) {
                self.maybe_auto_check_shared_review(ctx, id);
            }
        }
        if any_committed {
            self.command_state_key = None;
            ctx.request_repaint();
        }
    }

    fn refresh_views_after_background_scan(&mut self, id: pdfcraft_engine::DocId) {
        let Some(doc) = self.session.get(id) else {
            return;
        };
        for view in self.views.iter_mut().filter(|view| view.id == id) {
            // Hydrating metadata (annotations, links, outline, fields) leaves page rasters hot:
            // never call `invalidate_content()` here.
            view.ui_index.invalidate();
            view.comments_cache = None;
            view.bookmarks_cache = None;
            view.session.comments.document_changed(&doc.info);
        }
    }

    fn record_scan_watch_digest(&mut self, id: pdfcraft_engine::DocId, watch_info: Option<crate::ScanWatchInfo>) {
        let Some(info) = watch_info else {
            return;
        };
        let still_same_saved_file = self.session.get(id).is_some_and(|doc| {
            doc.path.as_deref().is_some_and(|p| std::path::Path::new(p) == info.path.as_path())
                && info.saved_bytes.upgrade().is_some_and(|b| std::sync::Arc::ptr_eq(&b, &doc.saved_bytes()))
        });
        if still_same_saved_file {
            self.watch.known_as_digest(id, &info.path, info.stamp, info.digest);
        }
    }
}
