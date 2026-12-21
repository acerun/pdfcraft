//! Shared parsed PDF handle, cooperative cancellation, and single-flight lazy parsing.

use std::collections::HashSet;
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use craft_pdf::interpret::SharedDecodeCache;
use craft_pdf::syntax::Pdf;

use crate::{OpenError, RequestKind};

static NEXT_PDF_ID: AtomicU64 = AtomicU64::new(1);

fn next_pdf_id() -> PdfId {
    PdfId(NEXT_PDF_ID.fetch_add(1, Ordering::Relaxed))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stable identifier for a parsed PDF instance or deferred handle.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct PdfId(u64);

/// Key identifying a page and request kind that previously failed or timed out.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct StuckKey {
    pub page: usize,
    pub kind: RequestKind,
}

/// Cooperative cancellation token shared across parsing, inspection, rendering, and text extraction.
#[derive(Clone, Default)]
pub struct RenderCancel {
    flag: Arc<AtomicBool>,
    external: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl fmt::Debug for RenderCancel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderCancel").field("cancelled", &self.flag.load(Ordering::Relaxed)).field("has_external", &self.external.is_some()).finish()
    }
}

impl RenderCancel {
    /// A token that starts uncancelled and has no external poll callback.
    pub fn none() -> Self {
        Self::default()
    }

    /// Wrap an existing shared cancellation flag.
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self { flag, external: None }
    }

    /// Wrap an external poll closure; once it returns `true`, the internal atomic flag is latched.
    pub fn from_poll(poll: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self { flag: Arc::new(AtomicBool::new(false)), external: Some(Arc::new(poll)) }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.poll_into_flag()
    }

    /// Request cancellation immediately.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Poll any external callback and latch a `true` result into the underlying atomic flag.
    pub(crate) fn poll_into_flag(&self) -> bool {
        if self.flag.load(Ordering::Acquire) {
            return true;
        }
        if let Some(external) = &self.external
            && external()
        {
            self.flag.store(true, Ordering::Release);
            return true;
        }
        false
    }

    /// The underlying atomic flag, suitable for passing to `InterpreterSettings::cancelled`.
    pub(crate) fn atomic(&self) -> &Arc<AtomicBool> {
        &self.flag
    }
}

/// Why resolving a [`ParsedPdfHandle`] did not yield a [`ParsedPdf`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseOutcome {
    Cancelled,
    Failed(String),
}

/// An immutable parsed PDF shared across inspection, rendering, and text extraction.
pub struct ParsedPdf {
    id: PdfId,
    bytes: Arc<Vec<u8>>,
    pdf: Pdf,
    shared_cache: SharedDecodeCache,
    stuck: Mutex<HashSet<StuckKey>>,
}

impl fmt::Debug for ParsedPdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedPdf").field("id", &self.id).field("bytes_len", &self.bytes.len()).field("pages", &self.page_count()).finish()
    }
}

impl ParsedPdf {
    /// Wrap an already-parsed [`Pdf`] and its source bytes.
    pub fn from_pdf(bytes: Arc<Vec<u8>>, pdf: Pdf) -> Arc<Self> {
        Self::from_pdf_with_id(next_pdf_id(), bytes, pdf)
    }

    fn from_pdf_with_id(id: PdfId, bytes: Arc<Vec<u8>>, pdf: Pdf) -> Arc<Self> {
        Arc::new(Self { id, bytes, pdf, shared_cache: SharedDecodeCache::default(), stuck: Mutex::new(HashSet::new()) })
    }

    /// Parse `bytes` using the viewer's parser policy.
    pub fn open(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<Arc<Self>, OpenError> {
        Self::open_cancellable(bytes, password, None)
    }

    /// Parse `bytes` with cooperative cancellation.
    pub fn open_cancellable(bytes: Arc<Vec<u8>>, password: Option<&str>, cancel: Option<&RenderCancel>) -> Result<Arc<Self>, OpenError> {
        Self::open_cancellable_with_id(next_pdf_id(), bytes, password, cancel)
    }

    fn open_cancellable_with_id(
        id: PdfId,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
        cancel: Option<&RenderCancel>,
    ) -> Result<Arc<Self>, OpenError> {
        let pdf = crate::backend::open_cancellable(Arc::clone(&bytes), password, cancel)?;
        Ok(Self::from_pdf_with_id(id, bytes, pdf))
    }

    pub fn id(&self) -> PdfId {
        self.id
    }

    pub fn bytes(&self) -> &Arc<Vec<u8>> {
        &self.bytes
    }

    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// Shared cross-worker cache of decoded images and content streams for this document.
    pub fn shared_cache(&self) -> &SharedDecodeCache {
        &self.shared_cache
    }

    pub(crate) fn pdf(&self) -> &Pdf {
        &self.pdf
    }

    pub(crate) fn is_stuck(&self, key: StuckKey) -> bool {
        lock(&self.stuck).contains(&key)
    }

    pub(crate) fn mark_stuck(&self, key: StuckKey) {
        lock(&self.stuck).insert(key);
    }
}

enum ParseState {
    Empty,
    #[cfg(not(target_arch = "wasm32"))]
    Loading {
        stop: Arc<AtomicBool>,
        waiters: usize,
        leader_detached: bool,
        generation: u64,
    },
    Ready(Arc<ParsedPdf>),
    Failed(String),
}

enum BytesSource {
    Memory(Arc<Vec<u8>>),
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
}

impl BytesSource {
    fn len(&self) -> usize {
        match self {
            Self::Memory(bytes) => bytes.len(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::File(path) => std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0),
        }
    }

    fn load(&self) -> Result<Arc<Vec<u8>>, OpenError> {
        match self {
            Self::Memory(bytes) => Ok(Arc::clone(bytes)),
            #[cfg(not(target_arch = "wasm32"))]
            Self::File(path) => std::fs::read(path).map(Arc::new).map_err(|e| OpenError::Invalid(format!("could not read {}: {e}", path.display()))),
        }
    }

    fn shares(&self, other: &Arc<Vec<u8>>) -> bool {
        match self {
            Self::Memory(bytes) => Arc::ptr_eq(bytes, other),
            #[cfg(not(target_arch = "wasm32"))]
            Self::File(_) => false,
        }
    }
}

struct ParsedPdfSlot {
    id: PdfId,
    bytes: BytesSource,
    password: Option<Arc<str>>,
    state: Mutex<ParseState>,
    #[cfg(not(target_arch = "wasm32"))]
    ready: Condvar,
    #[cfg(not(target_arch = "wasm32"))]
    next_generation: AtomicU64,
}

#[cfg(not(target_arch = "wasm32"))]
impl ParsedPdfSlot {
    fn release_waiter(&self, target_gen: u64) {
        let mut state = lock(&self.state);
        if let ParseState::Loading { stop, waiters, generation, .. } = &mut *state
            && *generation == target_gen
        {
            *waiters = waiters.saturating_sub(1);
            if *waiters == 0 {
                stop.store(true, Ordering::Release);
                *state = ParseState::Empty;
                self.ready.notify_all();
            }
        }
    }

    fn detach_leader(&self, target_gen: u64) {
        let mut state = lock(&self.state);
        if let ParseState::Loading { stop, waiters, leader_detached, generation } = &mut *state
            && *generation == target_gen
            && !*leader_detached
        {
            *leader_detached = true;
            *waiters = waiters.saturating_sub(1);
            if *waiters == 0 {
                stop.store(true, Ordering::Release);
                *state = ParseState::Empty;
                self.ready.notify_all();
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum AcquireAction {
    Ready(Arc<ParsedPdf>),
    Lead { generation: u64, stop: Arc<AtomicBool> },
}

/// Ensures an unexpected unwind on the parsing thread wakes all waiting callers.
#[cfg(not(target_arch = "wasm32"))]
struct ParseGuard<'a> {
    slot: &'a ParsedPdfSlot,
    generation: u64,
    completed: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ParseGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = lock(&self.slot.state);
        if matches!(&*state, ParseState::Loading { generation, .. } if *generation == self.generation) {
            *state = ParseState::Failed("document parsing failed unexpectedly".into());
            self.slot.ready.notify_all();
        }
    }
}

/// Ensures a waiting thread decrements the active waiter count even if a cancel callback unwinds.
#[cfg(not(target_arch = "wasm32"))]
struct WaiterGuard<'a> {
    slot: &'a ParsedPdfSlot,
    generation: u64,
    active: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.slot.release_waiter(self.generation);
        }
    }
}

/// Handle to a [`ParsedPdf`] that is either already parsed or parsed lazily with single-flight deduplication.
#[derive(Clone)]
pub struct ParsedPdfHandle(Arc<ParsedPdfSlot>);

impl fmt::Debug for ParsedPdfHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedPdfHandle")
            .field("id", &self.0.id)
            .field("bytes_len", &self.0.bytes.len())
            .field("ready", &self.try_get().is_some())
            .finish()
    }
}

impl ParsedPdfHandle {
    /// Create a handle that is already ready with zero extra parsing.
    pub fn from_parsed(parsed: Arc<ParsedPdf>) -> Self {
        Self(Arc::new(ParsedPdfSlot {
            id: parsed.id(),
            bytes: BytesSource::Memory(Arc::clone(parsed.bytes())),
            password: None,
            state: Mutex::new(ParseState::Ready(parsed)),
            #[cfg(not(target_arch = "wasm32"))]
            ready: Condvar::new(),
            #[cfg(not(target_arch = "wasm32"))]
            next_generation: AtomicU64::new(1),
        }))
    }

    /// Create a lazy handle that parses on first demand and deduplicates concurrent callers.
    pub fn deferred(bytes: Arc<Vec<u8>>, password: Option<Arc<str>>) -> Self {
        Self(Arc::new(ParsedPdfSlot {
            id: next_pdf_id(),
            bytes: BytesSource::Memory(bytes),
            password,
            state: Mutex::new(ParseState::Empty),
            #[cfg(not(target_arch = "wasm32"))]
            ready: Condvar::new(),
            #[cfg(not(target_arch = "wasm32"))]
            next_generation: AtomicU64::new(1),
        }))
    }

    /// Create a lazy handle backed by a file path on disk (for cold-hibernated clean documents).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn deferred_file(path: std::path::PathBuf, password: Option<Arc<str>>) -> Self {
        Self(Arc::new(ParsedPdfSlot {
            id: next_pdf_id(),
            bytes: BytesSource::File(path),
            password,
            state: Mutex::new(ParseState::Empty),
            ready: Condvar::new(),
            next_generation: AtomicU64::new(1),
        }))
    }

    pub fn id(&self) -> PdfId {
        self.0.id
    }

    /// Whether this handle's backing byte buffer is pointer-equal to `bytes`.
    pub fn shares_bytes(&self, bytes: &Arc<Vec<u8>>) -> bool {
        if self.0.bytes.shares(bytes) {
            return true;
        }
        self.try_get().is_some_and(|parsed| Arc::ptr_eq(parsed.bytes(), bytes))
    }

    /// Drops any ready [`ParsedPdf`] and clears its [`SharedDecodeCache`], returning the slot to
    /// `Empty` so subsequent renders re-parse lazily on demand. Returns `true` if a parsed instance
    /// was unloaded.
    pub fn unload_parsed(&self) -> bool {
        let removed = {
            let mut state = lock(&self.0.state);
            match &*state {
                ParseState::Ready(_) => match std::mem::replace(&mut *state, ParseState::Empty) {
                    ParseState::Ready(parsed) => Some(parsed),
                    _ => None,
                },
                _ => None,
            }
        };
        if let Some(parsed) = removed {
            parsed.shared_cache().clear();
            drop(parsed);
            true
        } else {
            false
        }
    }

    /// Return the parsed document if it is already ready, without starting a parse.
    pub fn try_get(&self) -> Option<Arc<ParsedPdf>> {
        match &*lock(&self.0.state) {
            ParseState::Ready(parsed) => Some(Arc::clone(parsed)),
            _ => None,
        }
    }

    /// Return the parsed document, parsing once on demand and deduplicating concurrent callers.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_or_open(&self, cancel: &RenderCancel) -> Result<Arc<ParsedPdf>, ParseOutcome> {
        let (generation, stop) = match self.acquire_or_lead(cancel)? {
            AcquireAction::Ready(parsed) => return Ok(parsed),
            AcquireAction::Lead { generation, stop } => (generation, stop),
        };
        let mut guard = ParseGuard { slot: &self.0, generation, completed: false };
        let leader_cancel = self.make_leader_cancel(generation, stop, cancel);
        let outcome = self
            .0
            .bytes
            .load()
            .and_then(|bytes| ParsedPdf::open_cancellable_with_id(self.0.id, bytes, self.0.password.as_deref(), Some(&leader_cancel)));
        guard.completed = true;
        self.finish_leader(generation, outcome, cancel)
    }

    /// Return the parsed document on single-threaded `wasm32`, parsing directly on first demand.
    #[cfg(target_arch = "wasm32")]
    pub fn get_or_open(&self, cancel: &RenderCancel) -> Result<Arc<ParsedPdf>, ParseOutcome> {
        if cancel.is_cancelled() {
            return Err(ParseOutcome::Cancelled);
        }
        {
            let state = lock(&self.0.state);
            match &*state {
                ParseState::Ready(parsed) => return Ok(Arc::clone(parsed)),
                ParseState::Failed(msg) => return Err(ParseOutcome::Failed(msg.clone())),
                ParseState::Empty => {}
            }
        }
        let outcome =
            self.0.bytes.load().and_then(|bytes| ParsedPdf::open_cancellable_with_id(self.0.id, bytes, self.0.password.as_deref(), Some(cancel)));
        let mut state = lock(&self.0.state);
        match outcome {
            Ok(parsed) => {
                *state = ParseState::Ready(Arc::clone(&parsed));
                drop(state);
                if cancel.is_cancelled() { Err(ParseOutcome::Cancelled) } else { Ok(parsed) }
            }
            Err(OpenError::Cancelled) => Err(ParseOutcome::Cancelled),
            Err(err) => {
                let msg = err.to_string();
                *state = ParseState::Failed(msg.clone());
                Err(ParseOutcome::Failed(msg))
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn acquire_or_lead(&self, cancel: &RenderCancel) -> Result<AcquireAction, ParseOutcome> {
        loop {
            if cancel.is_cancelled() {
                return Err(ParseOutcome::Cancelled);
            }
            let mut state = lock(&self.0.state);
            match &mut *state {
                ParseState::Ready(parsed) => return Ok(AcquireAction::Ready(Arc::clone(parsed))),
                ParseState::Failed(msg) => return Err(ParseOutcome::Failed(msg.clone())),
                ParseState::Empty => {
                    let generation = self.0.next_generation.fetch_add(1, Ordering::Relaxed);
                    let stop = Arc::new(AtomicBool::new(false));
                    *state = ParseState::Loading { stop: Arc::clone(&stop), waiters: 1, leader_detached: false, generation };
                    return Ok(AcquireAction::Lead { generation, stop });
                }
                ParseState::Loading { waiters, generation, .. } => {
                    *waiters = waiters.saturating_add(1);
                    let target_gen = *generation;
                    self.wait_for_generation(state, target_gen, cancel)?;
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wait_for_generation<'a>(&'a self, mut state: MutexGuard<'a, ParseState>, target_gen: u64, cancel: &RenderCancel) -> Result<(), ParseOutcome> {
        let mut waiter = WaiterGuard { slot: &self.0, generation: target_gen, active: true };
        loop {
            if !matches!(&*state, ParseState::Loading { generation, .. } if *generation == target_gen) {
                waiter.active = false;
                return Ok(());
            }
            let (guard, _) = self.0.ready.wait_timeout(state, Duration::from_millis(10)).unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if !matches!(&*state, ParseState::Loading { generation, .. } if *generation == target_gen) {
                waiter.active = false;
                return Ok(());
            }
            drop(state);
            if cancel.is_cancelled() {
                waiter.active = false;
                self.0.release_waiter(target_gen);
                return Err(ParseOutcome::Cancelled);
            }
            state = lock(&self.0.state);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn make_leader_cancel(&self, target_gen: u64, stop: Arc<AtomicBool>, cancel: &RenderCancel) -> RenderCancel {
        let slot = Arc::clone(&self.0);
        let cancel = cancel.clone();
        let detached = AtomicBool::new(false);
        RenderCancel::from_poll(move || {
            if stop.load(Ordering::Acquire) {
                return true;
            }
            if !detached.load(Ordering::Relaxed) && cancel.is_cancelled() {
                detached.store(true, Ordering::Relaxed);
                slot.detach_leader(target_gen);
            }
            stop.load(Ordering::Acquire)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_leader(
        &self,
        target_gen: u64,
        outcome: Result<Arc<ParsedPdf>, OpenError>,
        cancel: &RenderCancel,
    ) -> Result<Arc<ParsedPdf>, ParseOutcome> {
        let mut state = lock(&self.0.state);
        if let ParseState::Ready(existing) = &*state {
            let published = Arc::clone(existing);
            drop(state);
            return if cancel.is_cancelled() { Err(ParseOutcome::Cancelled) } else { Ok(published) };
        }
        let result = match outcome {
            Ok(parsed) => {
                if let ParseState::Loading { stop, .. } = &*state {
                    stop.store(true, Ordering::Release);
                }
                *state = ParseState::Ready(Arc::clone(&parsed));
                self.0.ready.notify_all();
                Ok(parsed)
            }
            Err(OpenError::Cancelled) => {
                if matches!(&*state, ParseState::Loading { generation, .. } if *generation == target_gen) {
                    *state = ParseState::Empty;
                    self.0.ready.notify_all();
                }
                Err(ParseOutcome::Cancelled)
            }
            Err(err) => {
                let msg = err.to_string();
                if matches!(&*state, ParseState::Loading { generation, .. } if *generation == target_gen) {
                    *state = ParseState::Failed(msg.clone());
                    self.0.ready.notify_all();
                }
                Err(ParseOutcome::Failed(msg))
            }
        };
        drop(state);
        if cancel.is_cancelled() { Err(ParseOutcome::Cancelled) } else { result }
    }
}

#[cfg(test)]
mod tests {
    use lopdf::dictionary;

    use super::*;

    fn minimal_pdf() -> Arc<Vec<u8>> {
        let mut doc = lopdf::Document::with_version("1.7");
        let pages = doc.new_object_id();
        let page = doc.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 100.into()],
        });
        doc.objects.insert(pages, lopdf::dictionary! { "Type" => "Pages", "Kids" => vec![lopdf::Object::Reference(page)], "Count" => 1 }.into());
        let catalog = doc.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        Arc::new(bytes)
    }

    #[test]
    fn parsed_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ParsedPdf>();
        assert_send_sync::<ParsedPdfHandle>();
        assert_send_sync::<RenderCancel>();
    }

    #[test]
    fn render_cancel_latches_atomic_and_external_poll() {
        let cancel = RenderCancel::none();
        assert!(!cancel.is_cancelled());
        cancel.cancel();
        assert!(cancel.is_cancelled());
        assert!(cancel.atomic().load(Ordering::Acquire));

        let shared = Arc::new(AtomicBool::new(false));
        let from_flag = RenderCancel::from_atomic(Arc::clone(&shared));
        assert!(!from_flag.is_cancelled());
        shared.store(true, Ordering::Release);
        assert!(from_flag.is_cancelled());

        let external = Arc::new(AtomicBool::new(false));
        let ext_clone = Arc::clone(&external);
        let polled = RenderCancel::from_poll(move || ext_clone.load(Ordering::Acquire));
        assert!(!polled.is_cancelled());
        external.store(true, Ordering::Release);
        assert!(polled.poll_into_flag());
        assert!(polled.atomic().load(Ordering::Acquire));
    }

    #[test]
    fn from_parsed_is_immediately_ready_and_tracks_stuck_keys() {
        let bytes = minimal_pdf();
        let parsed = ParsedPdf::open(Arc::clone(&bytes), None).unwrap();
        assert_eq!(parsed.page_count(), 1);
        let key = StuckKey { page: 0, kind: RequestKind::Pixels };
        assert!(!parsed.is_stuck(key));
        parsed.mark_stuck(key);
        assert!(parsed.is_stuck(key));

        let handle = ParsedPdfHandle::from_parsed(Arc::clone(&parsed));
        assert_eq!(handle.id(), parsed.id());
        let ready = handle.try_get().expect("ready immediately");
        assert!(Arc::ptr_eq(&parsed, &ready));
        let got = handle.get_or_open(&RenderCancel::none()).unwrap();
        assert!(Arc::ptr_eq(&parsed, &got));
    }

    #[test]
    fn deferred_handle_honors_cancel_and_caches_failure() {
        let handle = ParsedPdfHandle::deferred(minimal_pdf(), None);
        assert!(handle.try_get().is_none());
        let cancel = RenderCancel::none();
        cancel.cancel();
        assert_eq!(handle.get_or_open(&cancel).unwrap_err(), ParseOutcome::Cancelled);
        assert!(handle.try_get().is_none());

        let parsed = handle.get_or_open(&RenderCancel::none()).unwrap();
        assert_eq!(parsed.id(), handle.id());
        assert_eq!(parsed.page_count(), 1);

        let broken = ParsedPdfHandle::deferred(Arc::new(b"not a pdf".to_vec()), None);
        let first = broken.get_or_open(&RenderCancel::none()).unwrap_err();
        let second = broken.get_or_open(&RenderCancel::none()).unwrap_err();
        assert!(matches!(first, ParseOutcome::Failed(_)));
        assert_eq!(first, second);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn deferred_handle_deduplicates_concurrent_callers() {
        let handle = ParsedPdfHandle::deferred(minimal_pdf(), None);
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let h = handle.clone();
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    h.get_or_open(&RenderCancel::none()).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        for parsed in &results {
            assert_eq!(parsed.id(), handle.id());
            assert!(Arc::ptr_eq(&results[0], parsed));
        }
    }
}
