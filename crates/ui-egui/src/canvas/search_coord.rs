//! Dedicated off-thread search coordinator and compact per-page [`SearchIndex`].
//!
//! Keeps only ~3–4 KB per indexed page in [`SearchPage`] (instead of pinning ~250 KB `PageText`s
//! in `session.texts`), scans strictly forward from the reader's current page, supports instant
//! mid-page cancellation on every keystroke, and streams batched match results back to the UI.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use craft::host::Wake;
use pdfcraft_engine::{Document, TouchedPages};
use pdfcraft_render::{
    PageText, ParsedPdfHandle, PdfId, RenderCancel, RenderConfig, RenderPriority, RenderRequest, RenderRuntime, RenderStatus, RenderWarning,
    RequestKind, SearchPage,
};

#[cfg(not(target_arch = "wasm32"))]
use pdfcraft_render::PageRenderer;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;
#[cfg(not(target_arch = "wasm32"))]
use web_time::{Duration, Instant};

/// Pages per streamed batch from native search workers.
#[cfg(not(target_arch = "wasm32"))]
const BATCH_PAGES: usize = 32;
/// Maximum wall time before a native search worker flushes its partial batch.
#[cfg(not(target_arch = "wasm32"))]
const BATCH_INTERVAL: Duration = Duration::from_millis(16);
/// Small documents use a single search worker thread to avoid unnecessary thread fan-out.
#[cfg(not(target_arch = "wasm32"))]
const SMALL_DOC_SINGLE_THREAD: usize = 32;
/// Upper bound on concurrent search worker threads (keeps cores free for UI & visible renders).
#[cfg(not(target_arch = "wasm32"))]
const MAX_WORKERS: usize = 4;
/// Maximum batches drained per UI frame so massive single-letter queries never stall 60 FPS.
#[cfg(not(target_arch = "wasm32"))]
const MAX_BATCHES_PER_POLL: usize = 16;
/// Already-indexed small documents finish inline in <0.1 ms without spawning a worker thread.
const SMALL_INDEXED_SYNC_LIMIT: usize = 32;
/// Pages processed per inline poll step (4 on wasm32 to stay responsive; 32 in native inline tests).
const INLINE_BATCH_PAGES: usize = if cfg!(target_arch = "wasm32") { 4 } else { 32 };

/// Compact per-document search index (~3–4 KB/page) reused across queries while text is unchanged.
#[derive(Clone)]
pub(crate) struct SearchIndex {
    pub(crate) pdf_id: PdfId,
    pub(crate) pages: Arc<Vec<OnceLock<Option<Arc<SearchPage>>>>>,
    indexed_count: Arc<AtomicUsize>,
}

impl SearchIndex {
    pub(crate) fn new(pdf_id: PdfId, page_count: usize) -> Self {
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(OnceLock::new());
        }
        Self { pdf_id, pages: Arc::new(pages), indexed_count: Arc::new(AtomicUsize::new(0)) }
    }

    pub(crate) fn len(&self) -> usize {
        self.pages.len()
    }

    /// Returns the compact [`SearchPage`] for `page` if it has been indexed and succeeded.
    pub(crate) fn get(&self, page: usize) -> Option<&SearchPage> {
        self.pages.get(page)?.get()?.as_deref()
    }

    /// Whether `page` has already been processed (either indexed or known unreadable).
    pub(crate) fn is_known(&self, page: usize) -> bool {
        self.pages.get(page).and_then(OnceLock::get).is_some()
    }

    /// Whether every page slot in this index has been populated.
    pub(crate) fn all_indexed(&self) -> bool {
        self.indexed_count.load(Ordering::Acquire) >= self.pages.len()
    }

    /// Populates `page` from an already-extracted [`PageText`] if not yet indexed.
    pub(crate) fn insert_from_page_text(&self, page: usize, text: &PageText) {
        let Some(slot) = self.pages.get(page) else { return };
        if slot.get().is_some() {
            return;
        }
        let sp = Arc::new(text.search_page().clone());
        if slot.set(Some(sp)).is_ok() {
            self.indexed_count.fetch_add(1, Ordering::Release);
        }
    }

    fn insert_entry(&self, page: usize, entry: Option<Arc<SearchPage>>) {
        let Some(slot) = self.pages.get(page) else { return };
        if slot.set(entry).is_ok() {
            self.indexed_count.fetch_add(1, Ordering::Release);
        }
    }

    /// Builds a fresh index sharing `Arc<SearchPage>` handles for all unaffected pages while
    /// clearing the slots listed in `pages`.
    pub(crate) fn with_invalidated_pages(&self, new_pdf_id: PdfId, pages: &[usize]) -> Self {
        let mut invalid = vec![false; self.pages.len()];
        for &p in pages {
            if let Some(flag) = invalid.get_mut(p) {
                *flag = true;
            }
        }
        let mut next = Vec::with_capacity(self.pages.len());
        let mut known = 0usize;
        for (idx, slot) in self.pages.iter().enumerate() {
            let fresh = OnceLock::new();
            if !invalid[idx]
                && let Some(existing) = slot.get()
            {
                let _ = fresh.set(existing.clone());
                known += 1;
            }
            next.push(fresh);
        }
        Self { pdf_id: new_pdf_id, pages: Arc::new(next), indexed_count: Arc::new(AtomicUsize::new(known)) }
    }
}

/// One streamed batch of per-page search results: `(page, glyph_ranges, truncated)`.
pub(crate) struct SearchBatch {
    pub(crate) query_gen: u64,
    pub(crate) pages: Vec<(usize, Vec<Range<usize>>, bool)>,
    pub(crate) done: bool,
}

/// Parameters required to launch a full-document search on [`SearchCoordinator`].
pub(crate) struct SearchParams {
    pub(crate) parsed: ParsedPdfHandle,
    pub(crate) config: RenderConfig,
    pub(crate) runtime: Arc<RenderRuntime>,
    pub(crate) page_count: usize,
    pub(crate) start_page: usize,
    pub(crate) query: String,
    pub(crate) case_sensitive: bool,
    pub(crate) whole_words: bool,
    pub(crate) epoch: u64,
    pub(crate) run_inline: bool,
    pub(crate) wake: Wake,
}

/// Result of synchronizing the cached [`SearchIndex`] against the document's latest state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    Clean,
    InvalidatedPages(Vec<usize>),
    InvalidatedAll,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DocStamp {
    doc_gen: u64,
    reload_gen: u64,
    config_hash: u64,
    revisions_base: u64,
    page_count: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct ActiveSpec {
    epoch: u64,
    query: String,
    case_sensitive: bool,
    whole_words: bool,
}

#[cfg(not(target_arch = "wasm32"))]
struct ThreadedSearch {
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<SearchBatch>,
}

struct InlineSearch {
    parsed: ParsedPdfHandle,
    config: RenderConfig,
    runtime: Arc<RenderRuntime>,
    query: String,
    case_sensitive: bool,
    whole_words: bool,
    start_page: usize,
    page_count: usize,
    next_k: usize,
    query_gen: u64,
    wake: Wake,
}

impl InlineSearch {
    fn step(&mut self, index: &SearchIndex) -> SearchBatch {
        let mut pages = Vec::with_capacity(INLINE_BATCH_PAGES);
        let end = self.next_k.saturating_add(INLINE_BATCH_PAGES).min(self.page_count);
        for k in self.next_k..end {
            let page = (self.start_page + k) % self.page_count;
            let hit = if let Some(sp) = index.get(page) {
                let ranges = sp.find_opts(&self.query, self.case_sensitive, self.whole_words, usize::MAX);
                (page, ranges, sp.truncated)
            } else if index.is_known(page) {
                (page, Vec::new(), false)
            } else {
                let req = RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() };
                let out = self.runtime.render_blocking(&self.parsed, self.config.clone(), req, RenderPriority::Text, RenderCancel::none());
                let cut = out.warnings.contains(&RenderWarning::ContentTruncated);
                if out.status == RenderStatus::Ok
                    && let Some(text) = out.text
                {
                    let mut sp = SearchPage::from_page_text(&text);
                    if cut {
                        sp.truncated = true;
                    }
                    drop(text);
                    let truncated = sp.truncated;
                    let ranges = sp.find_opts(&self.query, self.case_sensitive, self.whole_words, usize::MAX);
                    index.insert_entry(page, Some(Arc::new(sp)));
                    (page, ranges, truncated)
                } else {
                    index.insert_entry(page, None);
                    (page, Vec::new(), cut)
                }
            };
            pages.push(hit);
        }
        self.next_k = end;
        let done = self.next_k >= self.page_count;
        if !done {
            self.wake.wake();
        }
        SearchBatch { query_gen: self.query_gen, pages, done }
    }
}

enum SearchMode {
    Idle,
    #[cfg(not(target_arch = "wasm32"))]
    Threaded(ThreadedSearch),
    Inline(InlineSearch),
}

/// Owns the per-view compact [`SearchIndex`] and background search execution.
pub(crate) struct SearchCoordinator {
    index: Option<SearchIndex>,
    stamp: Option<DocStamp>,
    active_spec: Option<ActiveSpec>,
    query_gen: u64,
    mode: SearchMode,
    immediate_batch: Option<SearchBatch>,
    searched_pages: usize,
    total_pages: usize,
    done: bool,
    more_queued: bool,
}

impl Default for SearchCoordinator {
    fn default() -> Self {
        Self {
            index: None,
            stamp: None,
            active_spec: None,
            query_gen: 0,
            mode: SearchMode::Idle,
            immediate_batch: None,
            searched_pages: 0,
            total_pages: 0,
            done: false,
            more_queued: false,
        }
    }
}

impl Drop for SearchCoordinator {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl SearchCoordinator {
    pub(crate) fn index(&self) -> Option<&SearchIndex> {
        self.index.as_ref()
    }

    pub(crate) fn insert_from_page_text(&self, page: usize, text: &PageText) {
        if let Some(index) = &self.index {
            index.insert_from_page_text(page, text);
        }
    }

    /// Synchronizes the compact [`SearchIndex`] against `doc`, keeping all pages hot across
    /// comment-only edits and partially invalidating only edited pages when possible.
    pub(crate) fn sync_document(&mut self, doc: &Document, parsed: &ParsedPdfHandle, config: &RenderConfig, revisions_base: u64) -> SyncOutcome {
        let now = DocStamp {
            doc_gen: doc.edit_generation(),
            reload_gen: doc.reload_generation(),
            config_hash: config_text_hash(config),
            revisions_base,
            page_count: doc.info.pages.len(),
        };
        let Some(prev) = self.stamp else {
            self.index = Some(SearchIndex::new(parsed.id(), now.page_count));
            self.stamp = Some(now);
            return SyncOutcome::Clean;
        };
        if self.index.is_none()
            || prev.reload_gen != now.reload_gen
            || prev.config_hash != now.config_hash
            || prev.revisions_base != now.revisions_base
            || prev.page_count != now.page_count
        {
            self.cancel();
            self.index = Some(SearchIndex::new(parsed.id(), now.page_count));
            self.stamp = Some(now);
            return SyncOutcome::InvalidatedAll;
        }
        if prev.doc_gen == now.doc_gen {
            return SyncOutcome::Clean;
        }
        self.sync_edit_impacts(doc, parsed, prev.doc_gen, now)
    }

    fn sync_edit_impacts(&mut self, doc: &Document, parsed: &ParsedPdfHandle, prev_gen: u64, now: DocStamp) -> SyncOutcome {
        let Some(impact) = doc.impacts_since(prev_gen) else {
            self.cancel();
            self.index = Some(SearchIndex::new(parsed.id(), now.page_count));
            self.stamp = Some(now);
            return SyncOutcome::InvalidatedAll;
        };
        if !impact.structure_changed && !impact.text_layer_changed {
            self.stamp = Some(now);
            return SyncOutcome::Clean;
        }
        if !impact.structure_changed {
            match &impact.touched {
                TouchedPages::None => {
                    self.stamp = Some(now);
                    return SyncOutcome::Clean;
                }
                TouchedPages::Pages(pages) => {
                    self.invalidate_pages(pages);
                    if let Some(idx) = &mut self.index {
                        idx.pdf_id = parsed.id();
                    }
                    self.stamp = Some(now);
                    return SyncOutcome::InvalidatedPages(pages.clone());
                }
                TouchedPages::All => {}
            }
        }
        self.cancel();
        self.index = Some(SearchIndex::new(parsed.id(), now.page_count));
        self.stamp = Some(now);
        SyncOutcome::InvalidatedAll
    }

    /// Whether a new search should be started for `(epoch, query, case_sensitive, whole_words)`.
    pub(crate) fn needs_start(&self, epoch: u64, query: &str, case_sensitive: bool, whole_words: bool) -> bool {
        self.active_spec
            .as_ref()
            .is_none_or(|spec| spec.epoch != epoch || spec.query != query || spec.case_sensitive != case_sensitive || spec.whole_words != whole_words)
    }

    /// Whether background or inline search work is currently in flight.
    pub(crate) fn is_active(&self) -> bool {
        !matches!(self.mode, SearchMode::Idle) || self.immediate_batch.is_some()
    }

    /// Whether this coordinator owns progress for the active query.
    pub(crate) fn has_search(&self) -> bool {
        self.active_spec.is_some()
    }

    /// Number of pages whose results have been applied to the UI for the active query.
    pub(crate) fn searched_pages(&self) -> usize {
        self.searched_pages
    }

    /// Whether `poll()` stopped at its per-frame cap or still has inline pages pending.
    pub(crate) fn has_more_queued(&self) -> bool {
        !self.done && (self.more_queued || matches!(self.mode, SearchMode::Inline(_)) || self.immediate_batch.is_some())
    }

    /// Cancels any active search immediately (setting `stop = true` for mid-page abort).
    pub(crate) fn cancel(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let SearchMode::Threaded(threaded) = &self.mode {
            threaded.stop.store(true, Ordering::Release);
        }
        self.mode = SearchMode::Idle;
        self.immediate_batch = None;
        self.active_spec = None;
        self.searched_pages = 0;
        self.total_pages = 0;
        self.done = false;
        self.more_queued = false;
    }

    /// Drops cached [`SearchPage`] entries for `pages` while keeping all other pages hot.
    pub(crate) fn invalidate_pages(&mut self, pages: &[usize]) {
        self.cancel();
        if !pages.is_empty()
            && let Some(idx) = &self.index
        {
            self.index = Some(idx.with_invalidated_pages(idx.pdf_id, pages));
        }
    }

    /// Drops the entire [`SearchIndex`] and cancels any running search.
    pub(crate) fn invalidate_all(&mut self) {
        self.cancel();
        self.index = None;
        self.stamp = None;
    }

    /// Cancels any prior search and starts a new search stepping strictly forward from `start_page`.
    pub(crate) fn start_search(&mut self, params: SearchParams) {
        self.cancel();
        self.query_gen = self.query_gen.wrapping_add(1);
        let query_gen = self.query_gen;

        let trimmed_empty = params.query.trim().is_empty();
        if trimmed_empty || params.page_count == 0 {
            self.done = true;
            return;
        }

        let start_page = params.start_page % params.page_count;
        self.active_spec = Some(ActiveSpec {
            epoch: params.epoch,
            query: params.query.clone(),
            case_sensitive: params.case_sensitive,
            whole_words: params.whole_words,
        });
        self.searched_pages = 0;
        self.total_pages = params.page_count;
        self.done = false;
        self.more_queued = false;

        let index = match &self.index {
            Some(existing) if existing.len() == params.page_count => existing.clone(),
            _ => {
                let fresh = SearchIndex::new(params.parsed.id(), params.page_count);
                self.index = Some(fresh.clone());
                fresh
            }
        };

        // Fast synchronous path for small documents that are already completely indexed.
        if params.page_count <= SMALL_INDEXED_SYNC_LIMIT && index.all_indexed() {
            let mut pages = Vec::with_capacity(params.page_count);
            for k in 0..params.page_count {
                let page = (start_page + k) % params.page_count;
                let hit = match index.get(page) {
                    Some(sp) => (page, sp.find_opts(&params.query, params.case_sensitive, params.whole_words, usize::MAX), sp.truncated),
                    None => (page, Vec::new(), false),
                };
                pages.push(hit);
            }
            self.immediate_batch = Some(SearchBatch { query_gen, pages, done: true });
            return;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if !params.run_inline
            && let Some(threaded) = spawn_workers(index, &params, start_page, query_gen)
        {
            self.mode = SearchMode::Threaded(threaded);
            return;
        }

        #[cfg(target_arch = "wasm32")]
        let _ = params.run_inline;

        self.mode = SearchMode::Inline(InlineSearch {
            parsed: params.parsed,
            config: params.config,
            runtime: params.runtime,
            query: params.query,
            case_sensitive: params.case_sensitive,
            whole_words: params.whole_words,
            start_page,
            page_count: params.page_count,
            next_k: 0,
            query_gen,
            wake: params.wake,
        });
    }

    /// Non-blocking drain of arrived search batches matching the active `query_gen`.
    pub(crate) fn poll(&mut self) -> Vec<SearchBatch> {
        self.more_queued = false;
        if let Some(batch) = self.immediate_batch.take() {
            self.record_batch(&batch);
            return vec![batch];
        }
        match &mut self.mode {
            SearchMode::Idle => Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            SearchMode::Threaded(_) => self.poll_threaded(),
            SearchMode::Inline(_) => self.poll_inline(),
        }
    }

    fn record_batch(&mut self, batch: &SearchBatch) {
        if batch.query_gen != self.query_gen {
            return;
        }
        self.searched_pages = self.searched_pages.saturating_add(batch.pages.len()).min(self.total_pages);
        if batch.done {
            self.searched_pages = self.total_pages;
            self.done = true;
        }
    }

    fn poll_inline(&mut self) -> Vec<SearchBatch> {
        let Some(index) = self.index.clone() else {
            self.mode = SearchMode::Idle;
            self.done = true;
            return Vec::new();
        };
        let batch = match &mut self.mode {
            SearchMode::Inline(inline) => inline.step(&index),
            _ => return Vec::new(),
        };
        self.record_batch(&batch);
        if batch.done {
            self.mode = SearchMode::Idle;
        }
        vec![batch]
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_threaded(&mut self) -> Vec<SearchBatch> {
        let mut out = Vec::new();
        let mut disconnected = false;
        let mut finished = false;
        if let SearchMode::Threaded(threaded) = &self.mode {
            while out.len() < MAX_BATCHES_PER_POLL {
                match threaded.rx.try_recv() {
                    Ok(batch) => {
                        if batch.query_gen != self.query_gen {
                            continue;
                        }
                        finished = batch.done;
                        out.push(batch);
                        if finished {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if !finished && !disconnected && out.len() >= MAX_BATCHES_PER_POLL {
                self.more_queued = true;
            }
        }
        for batch in &out {
            self.record_batch(batch);
        }
        if finished || disconnected {
            self.searched_pages = self.total_pages;
            self.done = true;
            self.mode = SearchMode::Idle;
        }
        out
    }
}

fn config_text_hash(config: &RenderConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    config.password.as_deref().hash(&mut hasher);
    config.layers.as_slice().hash(&mut hasher);
    config.annotations.as_slice().hash(&mut hasher);
    config.appearances.as_slice().hash(&mut hasher);
    config.system_fonts.hash(&mut hasher);
    config.for_print.hash(&mut hasher);
    config.hide_watermarks.hash(&mut hasher);
    hasher.finish()
}

#[cfg(not(target_arch = "wasm32"))]
struct WorkerShared {
    index: SearchIndex,
    parsed: ParsedPdfHandle,
    config: RenderConfig,
    query: Arc<str>,
    case_sensitive: bool,
    whole_words: bool,
    start_page: usize,
    page_count: usize,
    query_gen: u64,
    cursor: AtomicUsize,
    remaining_workers: AtomicUsize,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<SearchBatch>,
    wake: Wake,
}

#[cfg(not(target_arch = "wasm32"))]
fn worker_count(page_count: usize) -> usize {
    if page_count <= SMALL_DOC_SINGLE_THREAD {
        return 1;
    }
    let cpus = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(2);
    (cpus / 2).clamp(1, MAX_WORKERS).min(page_count)
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_workers(index: SearchIndex, params: &SearchParams, start_page: usize, query_gen: u64) -> Option<ThreadedSearch> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(WorkerShared {
        index,
        parsed: params.parsed.clone(),
        config: params.config.clone(),
        query: Arc::from(params.query.as_str()),
        case_sensitive: params.case_sensitive,
        whole_words: params.whole_words,
        start_page,
        page_count: params.page_count,
        query_gen,
        cursor: AtomicUsize::new(0),
        // Reserve 1 slot for the spawner so `done: true` cannot fire before all spawns finish.
        remaining_workers: AtomicUsize::new(1),
        stop: Arc::clone(&stop),
        tx,
        wake: params.wake.clone(),
    });

    let count = worker_count(params.page_count);
    let mut spawned = 0usize;
    for idx in 0..count {
        shared.remaining_workers.fetch_add(1, Ordering::AcqRel);
        let task = Arc::clone(&shared);
        let built = std::thread::Builder::new().name(format!("pdfcraft-search-{idx}")).spawn(move || run_worker(task));
        if built.is_ok() {
            spawned += 1;
        } else {
            shared.remaining_workers.fetch_sub(1, Ordering::AcqRel);
        }
    }

    if spawned == 0 {
        shared.remaining_workers.fetch_sub(1, Ordering::AcqRel);
        return None;
    }
    // Release the spawner's reservation; if all workers already completed, send the final `done`.
    if shared.remaining_workers.fetch_sub(1, Ordering::AcqRel) == 1 && !shared.stop.load(Ordering::Acquire) {
        let _ = shared.tx.send(SearchBatch { query_gen, pages: Vec::new(), done: true });
        shared.wake.wake();
    }
    Some(ThreadedSearch { stop, rx })
}

#[cfg(not(target_arch = "wasm32"))]
fn run_worker(shared: Arc<WorkerShared>) {
    let mut batch: Vec<(usize, Vec<Range<usize>>, bool)> = Vec::with_capacity(BATCH_PAGES);
    let mut last_flush = Instant::now();

    if shared.index.all_indexed() {
        run_indexed_loop(&shared, &mut batch, &mut last_flush);
    } else {
        let cancel = RenderCancel::from_atomic(Arc::clone(&shared.stop));
        match shared.parsed.get_or_open(&cancel) {
            Ok(ready) => {
                let mut renderer = PageRenderer::from_parsed(ready, shared.config.clone());
                let _ = renderer.with_session(|session| {
                    run_session_loop(&shared, session, &mut batch, &mut last_flush);
                });
            }
            Err(_) => {
                if !shared.stop.load(Ordering::Acquire) {
                    run_indexed_loop(&shared, &mut batch, &mut last_flush);
                }
            }
        }
    }

    let cancelled = shared.stop.load(Ordering::Acquire);
    let is_last = shared.remaining_workers.fetch_sub(1, Ordering::AcqRel) == 1;
    if !cancelled && (!batch.is_empty() || is_last) {
        let _ = shared.tx.send(SearchBatch { query_gen: shared.query_gen, pages: batch, done: is_last });
        shared.wake.wake();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_indexed_loop(shared: &WorkerShared, batch: &mut Vec<(usize, Vec<Range<usize>>, bool)>, last_flush: &mut Instant) {
    while !shared.stop.load(Ordering::Acquire) {
        let k = shared.cursor.fetch_add(1, Ordering::AcqRel);
        if k >= shared.page_count {
            break;
        }
        let page = (shared.start_page + k) % shared.page_count;
        let hit = match shared.index.get(page) {
            Some(sp) => (page, sp.find_opts(&shared.query, shared.case_sensitive, shared.whole_words, usize::MAX), sp.truncated),
            None => (page, Vec::new(), false),
        };
        batch.push(hit);
        if !maybe_flush_batch(shared, batch, last_flush, k) {
            break;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_session_loop(
    shared: &WorkerShared,
    session: &mut pdfcraft_render::RenderSession<'_>,
    batch: &mut Vec<(usize, Vec<Range<usize>>, bool)>,
    last_flush: &mut Instant,
) {
    while !shared.stop.load(Ordering::Acquire) {
        let k = shared.cursor.fetch_add(1, Ordering::AcqRel);
        if k >= shared.page_count {
            break;
        }
        let page = (shared.start_page + k) % shared.page_count;
        let Some(hit) = search_or_extract_page(shared, session, page) else {
            break;
        };
        batch.push(hit);
        if !maybe_flush_batch(shared, batch, last_flush, k) {
            break;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn search_or_extract_page(
    shared: &WorkerShared,
    session: &mut pdfcraft_render::RenderSession<'_>,
    page: usize,
) -> Option<(usize, Vec<Range<usize>>, bool)> {
    if let Some(sp) = shared.index.get(page) {
        let ranges = sp.find_opts(&shared.query, shared.case_sensitive, shared.whole_words, usize::MAX);
        return Some((page, ranges, sp.truncated));
    }
    if shared.index.is_known(page) {
        return Some((page, Vec::new(), false));
    }
    let req = RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() };
    let out = session.render(req, Some(&shared.stop));
    if out.status == RenderStatus::Cancelled || shared.stop.load(Ordering::Acquire) {
        return None;
    }
    let cut = out.warnings.contains(&RenderWarning::ContentTruncated);
    if out.status == RenderStatus::Ok
        && let Some(text) = out.text
    {
        let mut sp = SearchPage::from_page_text(&text);
        if cut {
            sp.truncated = true;
        }
        // Drop the ~250 KB PageText immediately so resident memory stays bounded to ~3 KB/page.
        drop(text);
        let truncated = sp.truncated;
        let ranges = sp.find_opts(&shared.query, shared.case_sensitive, shared.whole_words, usize::MAX);
        shared.index.insert_entry(page, Some(Arc::new(sp)));
        Some((page, ranges, truncated))
    } else {
        shared.index.insert_entry(page, None);
        Some((page, Vec::new(), cut))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn maybe_flush_batch(shared: &WorkerShared, batch: &mut Vec<(usize, Vec<Range<usize>>, bool)>, last_flush: &mut Instant, k: usize) -> bool {
    let early = k < 4 && !batch.is_empty();
    if early || batch.len() >= BATCH_PAGES || (!batch.is_empty() && last_flush.elapsed() >= BATCH_INTERVAL) {
        let pages = std::mem::take(batch);
        if shared.tx.send(SearchBatch { query_gen: shared.query_gen, pages, done: false }).is_err() {
            return false;
        }
        shared.wake.wake();
        *last_flush = Instant::now();
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use craft::host::Wake;
    use pdfcraft_render::{PageText, ParsedPdfHandle, RenderConfig, RenderRuntime, TextGlyph};

    use super::{SearchCoordinator, SearchIndex, SearchParams};

    fn sample_page_text(word: &str) -> PageText {
        let glyphs: Vec<TextGlyph> = word
            .chars()
            .enumerate()
            .map(|(i, c)| {
                let x0 = 10.0 + 8.0 * i as f32;
                let x1 = x0 + 8.0;
                TextGlyph {
                    text: c.into(),
                    rect: [x0, 20.0, x1, 32.0],
                    quad: [[x0, 32.0], [x1, 32.0], [x1, 20.0], [x0, 20.0]],
                    direction: [1.0, 0.0],
                }
            })
            .collect();
        let n = glyphs.len();
        PageText::new(glyphs, vec![0; n], vec![false; n], false)
    }

    fn multi_page_pdf(pages: &[&str]) -> Vec<u8> {
        let n = pages.len();
        let font = 3 + 2 * n;
        let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + 2 * i)).collect();
        let mut objs = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_string(), format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" "))];
        for (i, text) in pages.iter().enumerate() {
            let body = format!("BT /F1 14 Tf 20 150 Td ({text}) Tj ET");
            objs.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents {} 0 R /Resources << /Font << /F1 {font} 0 R >> >> >>",
                4 + 2 * i
            ));
            objs.push(format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()));
        }
        objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }

    #[test]
    fn search_index_caches_and_partially_invalidates_only_touched_pages() {
        let handle = ParsedPdfHandle::deferred(Arc::new(multi_page_pdf(&["alpha", "beta", "gamma"])), None);
        let idx = SearchIndex::new(handle.id(), 3);
        idx.insert_from_page_text(0, &sample_page_text("alpha"));
        idx.insert_from_page_text(1, &sample_page_text("beta"));
        idx.insert_from_page_text(2, &sample_page_text("gamma"));
        assert!(idx.all_indexed());
        assert_eq!(idx.get(1).unwrap().raw.as_ref(), "beta");

        let next = idx.with_invalidated_pages(handle.id(), &[1]);
        assert!(!next.all_indexed());
        assert_eq!(next.get(0).unwrap().raw.as_ref(), "alpha");
        assert!(next.get(1).is_none());
        assert_eq!(next.get(2).unwrap().raw.as_ref(), "gamma");
    }

    #[test]
    fn coordinator_searches_forward_from_start_page_and_reuses_index() {
        let bytes = Arc::new(multi_page_pdf(&["alpha", "clock one", "gamma", "clock two"]));
        let parsed = ParsedPdfHandle::deferred(bytes, None);
        let runtime = RenderRuntime::inline();
        let mut coord = SearchCoordinator::default();

        coord.start_search(SearchParams {
            parsed: parsed.clone(),
            config: RenderConfig::default(),
            runtime: Arc::clone(&runtime),
            page_count: 4,
            start_page: 2,
            query: "clock".into(),
            case_sensitive: false,
            whole_words: false,
            epoch: 1,
            run_inline: true,
            wake: Wake::none(),
        });

        let mut seen_order = Vec::new();
        let mut hit_pages = Vec::new();
        for batch in coord.poll() {
            for (page, ranges, _) in batch.pages {
                seen_order.push(page);
                if !ranges.is_empty() {
                    hit_pages.push(page);
                }
            }
        }
        assert_eq!(seen_order, vec![2, 3, 0, 1], "strictly forward from start_page wrapping around");
        assert_eq!(hit_pages, vec![3, 1]);
        assert_eq!(coord.searched_pages(), 4);
        assert!(coord.index().unwrap().all_indexed());

        // Second search reuses the populated SearchIndex immediately.
        coord.start_search(SearchParams {
            parsed,
            config: RenderConfig::default(),
            runtime,
            page_count: 4,
            start_page: 0,
            query: "alpha".into(),
            case_sensitive: false,
            whole_words: false,
            epoch: 2,
            run_inline: false,
            wake: Wake::none(),
        });
        let batches = coord.poll();
        assert_eq!(batches.len(), 1);
        assert!(batches[0].done);
        let matched: Vec<usize> = batches[0].pages.iter().filter(|(_, r, _)| !r.is_empty()).map(|(p, _, _)| *p).collect();
        assert_eq!(matched, vec![0]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn coordinator_threaded_search_streams_and_cancels_cleanly() {
        let bytes = Arc::new(multi_page_pdf(&["one", "target", "three", "target"]));
        let parsed = ParsedPdfHandle::deferred(bytes, None);
        let runtime = RenderRuntime::inline();
        let mut coord = SearchCoordinator::default();

        coord.start_search(SearchParams {
            parsed: parsed.clone(),
            config: RenderConfig::default(),
            runtime: Arc::clone(&runtime),
            page_count: 4,
            start_page: 1,
            query: "target".into(),
            case_sensitive: false,
            whole_words: false,
            epoch: 1,
            run_inline: false,
            wake: Wake::none(),
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut hit_pages = Vec::new();
        while std::time::Instant::now() < deadline && coord.is_active() {
            for batch in coord.poll() {
                for (page, ranges, _) in batch.pages {
                    if !ranges.is_empty() {
                        hit_pages.push(page);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        hit_pages.sort_unstable();
        assert_eq!(hit_pages, vec![1, 3]);
        assert_eq!(coord.searched_pages(), 4);

        // Starting an empty query cancels immediately with zero pending work.
        coord.start_search(SearchParams {
            parsed,
            config: RenderConfig::default(),
            runtime,
            page_count: 4,
            start_page: 0,
            query: "   ".into(),
            case_sensitive: false,
            whole_words: false,
            epoch: 2,
            run_inline: false,
            wake: Wake::none(),
        });
        assert!(!coord.is_active());
        assert!(coord.poll().is_empty());
    }
}
