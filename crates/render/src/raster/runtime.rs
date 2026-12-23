//! Unified persistent render runtime with stack-scoped warm caches, affinity scheduling,
//! cooperative cancellation bridging, and a non-destructive watchdog.
//!
//! Each worker binds an immutable [`Arc<ParsedPdf>`] on its stack and keeps separate `screen` and
//! `output` [`VariantCaches`] borrowing that document across consecutive requests. When evicted or
//! idle past [`IDLE_CACHE_TTL`], the worker exits its stack-scoped inner block, dropping its caches
//! and releasing `bound_pdf` with zero `unsafe`.

#[cfg(not(target_arch = "wasm32"))]
use std::cmp::Reverse;
use std::collections::{HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, OnceLock, PoisonError};
#[cfg(not(target_arch = "wasm32"))]
use std::thread::JoinHandle;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

#[cfg(not(target_arch = "wasm32"))]
use craft_pdf::interpret::SharedDecodeCache;
#[cfg(not(target_arch = "wasm32"))]
use craft_pdf::syntax::Pdf;

#[cfg(not(target_arch = "wasm32"))]
use super::uses_screen_cache;
use super::{
    AtomicRenderStats, RenderConfig, RenderErr, RenderRequest, RenderStats, RenderedPage, RequestKind, Stopwatch, VariantCaches, finish, lock,
    panic_message, render_page, request_settings, take_warnings,
};
use crate::parsed::{ParseOutcome, ParsedPdf, ParsedPdfHandle, PdfId, RenderCancel, StuckKey};
use crate::text::{ExtractError, PageText, TextFilter};

/// How long an idle worker keeps a bound [`ParsedPdf`] and its warm caches before releasing them.
#[cfg(not(target_arch = "wasm32"))]
const IDLE_CACHE_TTL: Duration = Duration::from_millis(500);

/// How long one render or text extraction may run before the watchdog reports [`crate::RenderStatus::TimedOut`].
#[cfg(not(target_arch = "wasm32"))]
const STUCK_AFTER: Duration = Duration::from_secs(15);

/// Grace period after a timeout for cooperative cancellation to unwind before abandoning the worker.
#[cfg(not(target_arch = "wasm32"))]
const UNWIND_GRACE: Duration = Duration::from_millis(250);

/// Polling cadence of the monitor thread while at least one worker slot is active.
#[cfg(not(target_arch = "wasm32"))]
const MONITOR_TICK: Duration = Duration::from_millis(10);

/// Scheduling priority for jobs submitted to [`RenderRuntime`]. Higher values run first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RenderPriority {
    Background = 0,
    Text = 1,
    Thumbnail = 2,
    Prefetch = 3,
    Tile = 4,
    VisiblePreview = 5,
    Visible = 6,
}

#[cfg(not(target_arch = "wasm32"))]
const PRIORITY_COUNT: usize = 7;

fn default_worker_count() -> usize {
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(4).div_ceil(2).clamp(2, 4)
    }
}

fn skipped_message(page: usize) -> String {
    format!("page {} was skipped earlier because rendering failed or took too long", page.saturating_add(1))
}

#[cfg(not(target_arch = "wasm32"))]
fn timeout_message(page: usize, is_text: bool, secs: f32) -> String {
    let what = if is_text { "text extraction for page" } else { "page" };
    format!("{what} {} took longer than {:.0} s and was skipped; the page may be damaged or extremely complex", page.saturating_add(1), secs.max(1.0))
}

/// Bounded set of [`PdfId`] values so eviction/accounting tables never grow without limit.
#[derive(Default)]
struct BoundedIdSet {
    set: HashSet<PdfId>,
    order: VecDeque<PdfId>,
}

impl BoundedIdSet {
    const MAX_ENTRIES: usize = 4096;

    fn insert(&mut self, id: PdfId) -> bool {
        if !self.set.insert(id) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > Self::MAX_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn contains(&self, id: PdfId) -> bool {
        self.set.contains(&id)
    }
}

struct OneShotState<T> {
    value: Option<T>,
    closed: bool,
}

struct OneShot<T> {
    state: Mutex<OneShotState<T>>,
    #[cfg(not(target_arch = "wasm32"))]
    ready: Condvar,
}

enum TakeOutcome<T> {
    Ready(T),
    Pending,
    Closed,
}

impl<T> OneShot<T> {
    #[cfg(not(target_arch = "wasm32"))]
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(OneShotState { value: None, closed: false }), ready: Condvar::new() })
    }

    fn ready(value: T) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(OneShotState { value: Some(value), closed: true }),
            #[cfg(not(target_arch = "wasm32"))]
            ready: Condvar::new(),
        })
    }

    fn try_send(&self, value: T) -> bool {
        let mut state = lock(&self.state);
        if state.value.is_some() {
            return false;
        }
        state.value = Some(value);
        state.closed = true;
        drop(state);
        #[cfg(not(target_arch = "wasm32"))]
        self.ready.notify_all();
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }

    fn try_take(&self) -> TakeOutcome<T> {
        let mut state = lock(&self.state);
        if let Some(value) = state.value.take() {
            TakeOutcome::Ready(value)
        } else if state.closed {
            TakeOutcome::Closed
        } else {
            TakeOutcome::Pending
        }
    }

    fn recv_blocking(&self) -> Option<T> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut state = lock(&self.state);
            while state.value.is_none() && !state.closed {
                state = self.ready.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.value.take()
        }
        #[cfg(target_arch = "wasm32")]
        {
            lock(&self.state).value.take()
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ReplySender<T>(Option<Arc<OneShot<T>>>);

#[cfg(not(target_arch = "wasm32"))]
impl<T> ReplySender<T> {
    fn new(slot: Arc<OneShot<T>>) -> Self {
        Self(Some(slot))
    }

    fn send(mut self, value: T) {
        if let Some(slot) = self.0.take() {
            let _ = slot.try_send(value);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> Drop for ReplySender<T> {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            slot.close();
        }
    }
}

/// Handle to a render job submitted to [`RenderRuntime::submit`].
///
/// Dropping a handle whose result has not yet been taken cancels the job cooperatively without
/// affecting other jobs sharing the same caller [`RenderCancel`].
pub struct RenderJobHandle {
    request: RenderRequest,
    stop: Arc<AtomicBool>,
    done: AtomicBool,
    oneshot: Arc<OneShot<RenderedPage>>,
}

impl RenderJobHandle {
    fn ready(request: RenderRequest, page: RenderedPage) -> Self {
        Self { request, stop: Arc::new(AtomicBool::new(false)), done: AtomicBool::new(true), oneshot: OneShot::ready(page) }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pending(request: RenderRequest, stop: Arc<AtomicBool>, oneshot: Arc<OneShot<RenderedPage>>) -> Self {
        Self { request, stop, done: AtomicBool::new(false), oneshot }
    }

    /// Block until the render finishes, is cancelled, or times out.
    pub fn recv(self) -> RenderedPage {
        self.done.store(true, Ordering::Release);
        self.oneshot.recv_blocking().unwrap_or_else(|| self.fallback_page())
    }

    /// Poll for a completed result without blocking.
    pub fn try_recv(&self) -> Option<RenderedPage> {
        match self.oneshot.try_take() {
            TakeOutcome::Ready(page) => {
                self.done.store(true, Ordering::Release);
                Some(page)
            }
            TakeOutcome::Closed => {
                if !self.done.swap(true, Ordering::AcqRel) {
                    Some(self.fallback_page())
                } else {
                    None
                }
            }
            TakeOutcome::Pending => None,
        }
    }

    /// Cancel this job cooperatively. Subsequent `recv` / `try_recv` calls receive a
    /// [`crate::RenderStatus::Cancelled`] result unless the job already completed.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.oneshot.try_send(RenderedPage::cancelled(self.request, 0, Vec::new()));
    }

    fn fallback_page(&self) -> RenderedPage {
        if self.stop.load(Ordering::Acquire) {
            RenderedPage::cancelled(self.request, 0, Vec::new())
        } else {
            RenderedPage::failed(self.request, "render runtime shut down before completing the request".into(), 0, Vec::new())
        }
    }
}

impl Drop for RenderJobHandle {
    fn drop(&mut self) {
        if !self.done.load(Ordering::Acquire) {
            self.stop.store(true, Ordering::Release);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum JobKind {
    Render(RenderRequest),
    FilteredText { page: usize, filter: TextFilter },
}

#[cfg(not(target_arch = "wasm32"))]
enum JobReply {
    Render { request: RenderRequest, sender: ReplySender<RenderedPage> },
    FilteredText { page: usize, sender: ReplySender<Result<PageText, ExtractError>> },
}

#[cfg(not(target_arch = "wasm32"))]
impl JobReply {
    fn send_cancelled(self) {
        match self {
            Self::Render { request, sender } => sender.send(RenderedPage::cancelled(request, 0, Vec::new())),
            Self::FilteredText { sender, .. } => sender.send(Err(ExtractError::Cancelled)),
        }
    }

    fn send_timed_out(self, secs: f32) {
        match self {
            Self::Render { request, sender } => {
                let msg = timeout_message(request.page, request.kind == RequestKind::Text, secs);
                sender.send(RenderedPage::timed_out(request, msg));
            }
            Self::FilteredText { page, sender } => {
                sender.send(Err(ExtractError::Failed(timeout_message(page, true, secs))));
            }
        }
    }

    fn send_failed(self, message: String) {
        match self {
            Self::Render { request, sender } => sender.send(RenderedPage::failed(request, message, 0, Vec::new())),
            Self::FilteredText { sender, .. } => sender.send(Err(ExtractError::Failed(message))),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct QueuedJob {
    pdf_id: PdfId,
    page: usize,
    seq: u64,
    parsed: ParsedPdfHandle,
    config: RenderConfig,
    kind: JobKind,
    cancel: RenderCancel,
    stop: Arc<AtomicBool>,
    reply: JobReply,
}

#[cfg(not(target_arch = "wasm32"))]
impl QueuedJob {
    fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cancel.poll_into_flag()
    }

    fn stuck_key(&self) -> StuckKey {
        match &self.kind {
            JobKind::Render(req) => StuckKey { page: req.page, kind: req.kind },
            JobKind::FilteredText { page, .. } => StuckKey { page: *page, kind: RequestKind::Text },
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct QueueState {
    buckets: [Vec<QueuedJob>; PRIORITY_COUNT],
    next_seq: u64,
    evicted: BoundedIdSet,
    started: bool,
    shutdown: bool,
    live_workers: usize,
    overflow_spawned: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for QueueState {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| Vec::new()),
            next_seq: 0,
            evicted: BoundedIdSet::default(),
            started: false,
            shutdown: false,
            live_workers: 0,
            overflow_spawned: 0,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl QueueState {
    fn is_empty(&self) -> bool {
        self.buckets.iter().all(Vec::is_empty)
    }

    fn push(&mut self, priority: RenderPriority, mut job: QueuedJob) {
        job.seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(bucket) = self.buckets.get_mut(priority as usize) {
            bucket.push(job);
        }
    }

    fn drain_all(&mut self) -> Vec<JobReply> {
        let mut replies = Vec::new();
        for bucket in &mut self.buckets {
            for job in bucket.drain(..) {
                job.stop.store(true, Ordering::Release);
                replies.push(job.reply);
            }
        }
        replies
    }

    fn sweep_cancelled(&mut self) -> Vec<JobReply> {
        let mut cancelled = Vec::new();
        for bucket in &mut self.buckets {
            prune_cancelled_bucket(bucket, &mut cancelled);
        }
        cancelled
    }

    fn pop_best(&mut self, bound_id: Option<PdfId>, last_page: Option<usize>) -> (Option<QueuedJob>, Vec<JobReply>) {
        let mut cancelled = Vec::new();
        for bucket in self.buckets.iter_mut().rev() {
            prune_cancelled_bucket(bucket, &mut cancelled);
            if let Some(best_idx) = best_job_index(bucket, bound_id, last_page) {
                let job = bucket.swap_remove(best_idx);
                return (Some(job), cancelled);
            }
        }
        (None, cancelled)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn prune_cancelled_bucket(bucket: &mut Vec<QueuedJob>, cancelled: &mut Vec<JobReply>) {
    let mut i = 0;
    while let Some(job) = bucket.get(i) {
        if job.is_cancelled() {
            let dropped = bucket.swap_remove(i);
            dropped.stop.store(true, Ordering::Release);
            cancelled.push(dropped.reply);
        } else {
            i += 1;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn job_affinity_key(job: &QueuedJob, bound_id: Option<PdfId>, last_page: Option<usize>) -> (u8, Reverse<u64>) {
    let affinity = match (bound_id, last_page) {
        (Some(bid), Some(lp)) if job.pdf_id == bid && job.page == lp => 2,
        (Some(bid), _) if job.pdf_id == bid => 1,
        _ => 0,
    };
    (affinity, Reverse(job.seq))
}

#[cfg(not(target_arch = "wasm32"))]
fn best_job_index(bucket: &[QueuedJob], bound_id: Option<PdfId>, last_page: Option<usize>) -> Option<usize> {
    bucket.iter().enumerate().max_by_key(|(_, job)| job_affinity_key(job, bound_id, last_page)).map(|(idx, _)| idx)
}

#[cfg(not(target_arch = "wasm32"))]
enum ActiveStage {
    Parsing,
    Running { pdf: Arc<ParsedPdf>, stuck_key: StuckKey, started: Instant, timed_out_at: Option<Instant> },
}

#[cfg(not(target_arch = "wasm32"))]
struct ActiveSlot {
    cancel: RenderCancel,
    stop: Arc<AtomicBool>,
    reply: Option<JobReply>,
    abandoned: bool,
    stage: ActiveStage,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct ActiveState {
    slots: Vec<Option<ActiveSlot>>,
    /// Number of currently running, non-abandoned slots. The monitor parks when this is 0.
    active_count: usize,
    shutdown: bool,
}

struct RuntimeInner {
    #[cfg(not(target_arch = "wasm32"))]
    base_workers: usize,
    #[cfg(not(target_arch = "wasm32"))]
    spawned_base: OnceLock<usize>,
    #[cfg(not(target_arch = "wasm32"))]
    queue: Mutex<QueueState>,
    #[cfg(not(target_arch = "wasm32"))]
    queue_cv: Condvar,
    #[cfg(not(target_arch = "wasm32"))]
    active: Mutex<ActiveState>,
    #[cfg(not(target_arch = "wasm32"))]
    active_cv: Condvar,
    #[cfg(not(target_arch = "wasm32"))]
    threads: Mutex<Vec<JoinHandle<()>>>,
    #[cfg(not(target_arch = "wasm32"))]
    idle_cache_ttl: Duration,
    #[cfg(not(target_arch = "wasm32"))]
    stuck_after: Duration,
    #[cfg(not(target_arch = "wasm32"))]
    unwind_grace: Duration,
    counted_parses: Mutex<BoundedIdSet>,
    stats: AtomicRenderStats,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    test_delay: Mutex<Option<(usize, Duration)>>,
}

impl RuntimeInner {
    fn new(workers: usize) -> Self {
        #[cfg(target_arch = "wasm32")]
        let _ = workers;
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            base_workers: workers,
            #[cfg(not(target_arch = "wasm32"))]
            spawned_base: OnceLock::new(),
            #[cfg(not(target_arch = "wasm32"))]
            queue: Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            queue_cv: Condvar::new(),
            #[cfg(not(target_arch = "wasm32"))]
            active: Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            active_cv: Condvar::new(),
            #[cfg(not(target_arch = "wasm32"))]
            threads: Mutex::default(),
            #[cfg(not(target_arch = "wasm32"))]
            idle_cache_ttl: IDLE_CACHE_TTL,
            #[cfg(not(target_arch = "wasm32"))]
            stuck_after: STUCK_AFTER,
            #[cfg(not(target_arch = "wasm32"))]
            unwind_grace: UNWIND_GRACE,
            counted_parses: Mutex::default(),
            stats: AtomicRenderStats::default(),
            #[cfg(all(test, not(target_arch = "wasm32")))]
            test_delay: Mutex::default(),
        }
    }

    fn record_parse_once(&self, id: PdfId) {
        if lock(&self.counted_parses).insert(id) {
            self.stats.parser_builds.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Shared, persistent rendering runtime with lazy worker startup, stack-scoped warm caches,
/// affinity scheduling, cooperative cancellation, and a non-destructive watchdog.
pub struct RenderRuntime {
    inner: Arc<RuntimeInner>,
}

impl RenderRuntime {
    /// Create a lazily-started persistent runtime sized for this machine (`available_parallelism.clamp(2, 8) - 1`).
    /// Spawns zero threads until the first job is submitted. Always runs inline on `wasm32`.
    pub fn new() -> Arc<Self> {
        Self::with_workers(default_worker_count())
    }

    /// Create a lazily-started runtime with `workers` worker threads (`0` runs inline; always inline on `wasm32`).
    pub fn with_workers(workers: usize) -> Arc<Self> {
        let workers = if cfg!(target_arch = "wasm32") { 0 } else { workers };
        Arc::new(Self { inner: Arc::new(RuntimeInner::new(workers)) })
    }

    /// Create an inline runtime that executes all requests on the caller's thread without spawning threads.
    pub fn inline() -> Arc<Self> {
        Arc::new(Self { inner: Arc::new(RuntimeInner::new(0)) })
    }

    /// Submit an asynchronous render request and return a [`RenderJobHandle`] for polling, blocking, or cancelling.
    pub fn submit(
        &self,
        parsed: &ParsedPdfHandle,
        config: RenderConfig,
        req: RenderRequest,
        priority: RenderPriority,
        cancel: RenderCancel,
    ) -> RenderJobHandle {
        if cancel.is_cancelled() {
            return RenderJobHandle::ready(req, RenderedPage::cancelled(req, 0, Vec::new()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.ensure_workers_started() {
            return self.enqueue_render(parsed, config, req, priority, cancel);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = priority;
        let page = execute_render_inline(&self.inner, parsed, &config, req, &cancel);
        RenderJobHandle::ready(req, page)
    }

    /// Render one page and block until it finishes, is cancelled, or times out.
    pub fn render_blocking(
        &self,
        parsed: &ParsedPdfHandle,
        config: RenderConfig,
        req: RenderRequest,
        priority: RenderPriority,
        cancel: RenderCancel,
    ) -> RenderedPage {
        self.submit(parsed, config, req, priority, cancel).recv()
    }

    /// Extract one page's text with semantic exclusions, reusing warm worker caches when available.
    pub fn filtered_text_blocking(
        &self,
        parsed: &ParsedPdfHandle,
        config: RenderConfig,
        page: usize,
        filter: TextFilter,
        cancel: RenderCancel,
    ) -> Result<PageText, ExtractError> {
        if cancel.is_cancelled() {
            return Err(ExtractError::Cancelled);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.ensure_workers_started() {
            return self.enqueue_filtered_text_blocking(parsed, config, page, filter, cancel);
        }
        execute_filtered_text_inline(&self.inner, parsed, &config, page, filter, &cancel)
    }

    /// Evict a closed document so idle workers immediately drop their bound [`Arc<ParsedPdf>`] and caches.
    pub fn evict(&self, pdf_id: PdfId) {
        #[cfg(target_arch = "wasm32")]
        let _ = pdf_id;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut state = lock(&self.inner.queue);
            state.evicted.insert(pdf_id);
            drop(state);
            self.inner.queue_cv.notify_all();
        }
    }

    /// Snapshot cumulative work counters for this runtime.
    pub fn stats(&self) -> RenderStats {
        self.inner.stats.snapshot()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ensure_workers_started(&self) -> bool {
        if self.inner.base_workers == 0 {
            return false;
        }
        let spawned = *self.inner.spawned_base.get_or_init(|| {
            if lock(&self.inner.queue).shutdown {
                return 0;
            }
            let count = spawn_initial_threads(&self.inner);
            let mut queue = lock(&self.inner.queue);
            queue.started = true;
            queue.live_workers = count;
            count
        });
        spawned > 0
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn enqueue_render(
        &self,
        parsed: &ParsedPdfHandle,
        config: RenderConfig,
        req: RenderRequest,
        priority: RenderPriority,
        cancel: RenderCancel,
    ) -> RenderJobHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let oneshot = OneShot::new();
        let job = QueuedJob {
            pdf_id: parsed.id(),
            page: req.page,
            seq: 0,
            parsed: parsed.clone(),
            config,
            kind: JobKind::Render(req),
            cancel,
            stop: Arc::clone(&stop),
            reply: JobReply::Render { request: req, sender: ReplySender::new(Arc::clone(&oneshot)) },
        };
        if let Err(reply) = enqueue_job(&self.inner, priority, job) {
            reply.send_failed("all render workers exceeded their time limits".into());
        }
        RenderJobHandle::pending(req, stop, oneshot)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn enqueue_filtered_text_blocking(
        &self,
        parsed: &ParsedPdfHandle,
        config: RenderConfig,
        page: usize,
        filter: TextFilter,
        cancel: RenderCancel,
    ) -> Result<PageText, ExtractError> {
        let stop = Arc::new(AtomicBool::new(false));
        let oneshot = OneShot::new();
        let job = QueuedJob {
            pdf_id: parsed.id(),
            page,
            seq: 0,
            parsed: parsed.clone(),
            config,
            kind: JobKind::FilteredText { page, filter },
            cancel,
            stop,
            reply: JobReply::FilteredText { page, sender: ReplySender::new(Arc::clone(&oneshot)) },
        };
        if let Err(reply) = enqueue_job(&self.inner, RenderPriority::Text, job) {
            reply.send_failed("all render workers exceeded their time limits".into());
        }
        oneshot.recv_blocking().unwrap_or(Err(ExtractError::Cancelled))
    }
}

impl Drop for RenderRuntime {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let drained = {
                let mut queue = lock(&self.inner.queue);
                queue.shutdown = true;
                queue.drain_all()
            };
            self.inner.queue_cv.notify_all();
            for reply in drained {
                reply.send_cancelled();
            }

            let active_replies = {
                let mut active = lock(&self.inner.active);
                active.shutdown = true;
                let mut replies = Vec::new();
                for slot in active.slots.iter_mut().flatten() {
                    slot.stop.store(true, Ordering::Release);
                    if let Some(reply) = slot.reply.take() {
                        replies.push(reply);
                    }
                }
                replies
            };
            self.inner.active_cv.notify_all();
            for reply in active_replies {
                reply.send_cancelled();
            }
        }
    }
}

fn resolve_inline(inner: &RuntimeInner, parsed: &ParsedPdfHandle, cancel: &RenderCancel) -> Result<Arc<ParsedPdf>, ParseOutcome> {
    if let Some(pdf) = parsed.try_get() {
        return Ok(pdf);
    }
    let pdf = parsed.get_or_open(cancel)?;
    inner.record_parse_once(pdf.id());
    Ok(pdf)
}

fn execute_render_inline(
    inner: &RuntimeInner,
    parsed: &ParsedPdfHandle,
    config: &RenderConfig,
    req: RenderRequest,
    cancel: &RenderCancel,
) -> RenderedPage {
    let start = Stopwatch::start();
    let pdf = match resolve_inline(inner, parsed, cancel) {
        Ok(pdf) => pdf,
        Err(ParseOutcome::Cancelled) => return RenderedPage::cancelled(req, start.millis(), Vec::new()),
        Err(ParseOutcome::Failed(msg)) => return RenderedPage::failed(req, msg, start.millis(), Vec::new()),
    };
    let stuck_key = StuckKey { page: req.page, kind: req.kind };
    if pdf.is_stuck(stuck_key) {
        return RenderedPage::failed(req, skipped_message(req.page), 0, Vec::new());
    }
    inner.stats.record_request(req);
    let caches = VariantCaches::with_shared(pdf.shared_cache().clone());
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let base_settings = config.settings();
    let settings = request_settings(&base_settings, Arc::clone(&warnings), Some(cancel.atomic()));
    let r = render_page(pdf.pdf(), &caches, &settings, config, req);
    if matches!(r, Err(RenderErr::Failed { panicked: true, .. })) {
        pdf.mark_stuck(stuck_key);
    }
    finish(req, start, r, take_warnings(&warnings))
}

fn execute_filtered_text_inline(
    inner: &RuntimeInner,
    parsed: &ParsedPdfHandle,
    config: &RenderConfig,
    page: usize,
    filter: TextFilter,
    cancel: &RenderCancel,
) -> Result<PageText, ExtractError> {
    let pdf = match resolve_inline(inner, parsed, cancel) {
        Ok(pdf) => pdf,
        Err(ParseOutcome::Cancelled) => return Err(ExtractError::Cancelled),
        Err(ParseOutcome::Failed(msg)) => return Err(ExtractError::Failed(msg)),
    };
    let stuck_key = StuckKey { page, kind: RequestKind::Text };
    if pdf.is_stuck(stuck_key) {
        return Err(ExtractError::Failed(skipped_message(page)));
    }
    inner.stats.record_filtered_text();
    let caches = VariantCaches::with_shared(pdf.shared_cache().clone());
    let mut settings = config.settings();
    settings.cancelled = Some(Arc::clone(cancel.atomic()));
    match catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_with_cache(pdf.pdf(), page, &caches.text, &settings, filter))) {
        Ok(result) => result,
        Err(panic) => {
            pdf.mark_stuck(stuck_key);
            Err(ExtractError::Failed(format!("text extraction crashed on page {}: {}", page.saturating_add(1), panic_message(&panic))))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn enqueue_job(inner: &RuntimeInner, priority: RenderPriority, job: QueuedJob) -> Result<(), JobReply> {
    let mut queue = lock(&inner.queue);
    if queue.shutdown || (queue.started && queue.live_workers == 0) {
        return Err(job.reply);
    }
    queue.push(priority, job);
    drop(queue);
    inner.queue_cv.notify_one();
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_initial_threads(inner: &Arc<RuntimeInner>) -> usize {
    let mut handles = Vec::with_capacity(inner.base_workers + 1);
    let mut spawned = 0;
    for _ in 0..inner.base_workers {
        let worker_id = allocate_worker_slot(inner);
        let shared = Arc::clone(inner);
        match std::thread::Builder::new().name(format!("pdfcraft-render-{worker_id}")).spawn(move || worker_loop(shared, worker_id)) {
            Ok(handle) => {
                handles.push(handle);
                spawned += 1;
            }
            Err(err) => {
                log::error!("could not spawn render worker {worker_id}: {err}");
            }
        }
    }
    if spawned > 0 {
        let shared = Arc::clone(inner);
        match std::thread::Builder::new().name("pdfcraft-render-monitor".into()).spawn(move || monitor_loop(shared)) {
            Ok(handle) => handles.push(handle),
            Err(err) => log::error!("could not spawn render monitor thread: {err}"),
        }
    }
    lock(&inner.threads).extend(handles);
    spawned
}

#[cfg(not(target_arch = "wasm32"))]
fn allocate_worker_slot(inner: &RuntimeInner) -> usize {
    let mut active = lock(&inner.active);
    let worker_id = active.slots.len();
    active.slots.push(None);
    worker_id
}

#[cfg(not(target_arch = "wasm32"))]
enum PopOutcome {
    Job(Box<QueuedJob>),
    IdleTimeout,
    Evicted,
    Shutdown,
}

#[cfg(not(target_arch = "wasm32"))]
enum BoundExit {
    Rebind(Box<QueuedJob>),
    IdleOrEvicted,
    ShutdownOrAbandoned,
}

#[cfg(not(target_arch = "wasm32"))]
enum ResolveOutcome {
    Ready(Arc<ParsedPdf>, Box<QueuedJob>),
    Done,
    Shutdown,
}

#[cfg(not(target_arch = "wasm32"))]
fn is_shutdown(inner: &RuntimeInner) -> bool {
    lock(&inner.queue).shutdown
}

#[cfg(not(target_arch = "wasm32"))]
fn worker_loop(shared: Arc<RuntimeInner>, worker_id: usize) {
    let mut pending_job: Option<Box<QueuedJob>> = None;
    loop {
        let first_job = match pending_job.take() {
            Some(job) => *job,
            None => match pop_unbound(&shared) {
                PopOutcome::Job(job) => *job,
                PopOutcome::Shutdown => return,
                PopOutcome::IdleTimeout | PopOutcome::Evicted => continue,
            },
        };
        let (bound_pdf, first_job) = match resolve_pdf(&shared, worker_id, first_job) {
            ResolveOutcome::Ready(pdf, job) => (pdf, *job),
            ResolveOutcome::Done => continue,
            ResolveOutcome::Shutdown => return,
        };
        let exit = run_bound_loop(&shared, worker_id, &bound_pdf, first_job);
        drop(bound_pdf);
        match exit {
            BoundExit::Rebind(job) => pending_job = Some(job),
            BoundExit::IdleOrEvicted => {}
            BoundExit::ShutdownOrAbandoned => return,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn combined_cancel(stop: &Arc<AtomicBool>, cancel: &RenderCancel) -> RenderCancel {
    let stop = Arc::clone(stop);
    let cancel = cancel.clone();
    RenderCancel::from_poll(move || stop.load(Ordering::Acquire) || cancel.poll_into_flag())
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_pdf(shared: &RuntimeInner, worker_id: usize, mut job: QueuedJob) -> ResolveOutcome {
    if job.is_cancelled() {
        job.stop.store(true, Ordering::Release);
        job.reply.send_cancelled();
        return ResolveOutcome::Done;
    }
    if let Some(pdf) = job.parsed.try_get() {
        return ResolveOutcome::Ready(pdf, Box::new(job));
    }

    let parse_cancel = combined_cancel(&job.stop, &job.cancel);
    let parsed_handle = job.parsed.clone();
    let placeholder_reply = job.reply;
    install_active_slot(
        shared,
        worker_id,
        ActiveSlot {
            cancel: job.cancel.clone(),
            stop: Arc::clone(&job.stop),
            reply: Some(placeholder_reply),
            abandoned: false,
            stage: ActiveStage::Parsing,
        },
    );

    let outcome = catch_unwind(AssertUnwindSafe(|| parsed_handle.get_or_open(&parse_cancel)))
        .unwrap_or_else(|panic| Err(ParseOutcome::Failed(format!("document parsing crashed: {}", panic_message(&panic)))));
    let (reply, abandoned) = clear_active_slot(shared, worker_id);
    if abandoned || is_shutdown(shared) {
        if let Some(reply) = reply {
            reply.send_cancelled();
        }
        return ResolveOutcome::Shutdown;
    }
    let Some(reply) = reply else {
        return ResolveOutcome::Done;
    };
    match outcome {
        Ok(pdf) => {
            shared.record_parse_once(pdf.id());
            job.reply = reply;
            ResolveOutcome::Ready(pdf, Box::new(job))
        }
        Err(ParseOutcome::Cancelled) => {
            reply.send_cancelled();
            ResolveOutcome::Done
        }
        Err(ParseOutcome::Failed(msg)) => {
            reply.send_failed(msg);
            ResolveOutcome::Done
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct WorkerCaches<'a> {
    screen: VariantCaches<'a>,
    output: VariantCaches<'a>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> WorkerCaches<'a> {
    fn with_shared(shared: &SharedDecodeCache) -> Self {
        Self { screen: VariantCaches::with_shared(shared.clone()), output: VariantCaches::with_shared(shared.clone()) }
    }

    fn select(&mut self, use_screen: bool) -> &mut VariantCaches<'a> {
        if use_screen { &mut self.screen } else { &mut self.output }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_bound_loop(shared: &RuntimeInner, worker_id: usize, bound_pdf: &Arc<ParsedPdf>, first_job: QueuedJob) -> BoundExit {
    let bound_id = bound_pdf.id();
    let pdf = bound_pdf.pdf();
    let mut caches = WorkerCaches::with_shared(bound_pdf.shared_cache());
    let mut current = first_job;
    loop {
        let last_page = Some(current.page);
        if !execute_bound_job(shared, worker_id, bound_pdf, pdf, &mut caches, current) {
            return BoundExit::ShutdownOrAbandoned;
        }
        match pop_bound_with_ttl(shared, bound_id, last_page) {
            PopOutcome::Job(job) if job.pdf_id == bound_id => current = *job,
            PopOutcome::Job(job) => return BoundExit::Rebind(job),
            PopOutcome::IdleTimeout | PopOutcome::Evicted => return BoundExit::IdleOrEvicted,
            PopOutcome::Shutdown => return BoundExit::ShutdownOrAbandoned,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum ExecResult {
    Render(RenderedPage),
    FilteredText(Result<PageText, ExtractError>),
}

#[cfg(not(target_arch = "wasm32"))]
fn execute_bound_job<'a>(
    shared: &RuntimeInner,
    worker_id: usize,
    bound_pdf: &Arc<ParsedPdf>,
    pdf: &'a Pdf,
    worker_caches: &mut WorkerCaches<'a>,
    job: QueuedJob,
) -> bool {
    if job.is_cancelled() {
        job.stop.store(true, Ordering::Release);
        job.reply.send_cancelled();
        return !is_shutdown(shared);
    }
    let stuck_key = job.stuck_key();
    if bound_pdf.is_stuck(stuck_key) {
        job.reply.send_failed(skipped_message(job.page));
        return !is_shutdown(shared);
    }

    let use_screen = match &job.kind {
        JobKind::Render(req) => {
            shared.stats.record_request(*req);
            uses_screen_cache(&job.config, req)
        }
        JobKind::FilteredText { .. } => {
            shared.stats.record_filtered_text();
            job.config.system_fonts
        }
    };
    let caches = worker_caches.select(use_screen);

    install_active_slot(
        shared,
        worker_id,
        ActiveSlot {
            cancel: job.cancel.clone(),
            stop: Arc::clone(&job.stop),
            reply: Some(job.reply),
            abandoned: false,
            stage: ActiveStage::Running { pdf: Arc::clone(bound_pdf), stuck_key, started: Instant::now(), timed_out_at: None },
        },
    );

    #[cfg(test)]
    maybe_run_test_delay(shared, job.page, &job.stop);

    let output_result = run_job_work(bound_pdf, pdf, caches, &job.config, &job.stop, stuck_key, job.kind);
    let (reply, abandoned) = clear_active_slot(shared, worker_id);
    if let Some(reply) = reply {
        deliver_exec_result(reply, output_result);
    }
    !abandoned && !is_shutdown(shared)
}

#[cfg(not(target_arch = "wasm32"))]
fn run_job_work<'a>(
    bound_pdf: &Arc<ParsedPdf>,
    pdf: &'a Pdf,
    caches: &mut VariantCaches<'a>,
    config: &RenderConfig,
    stop: &Arc<AtomicBool>,
    stuck_key: StuckKey,
    kind: JobKind,
) -> ExecResult {
    match kind {
        JobKind::Render(req) => {
            let start = Stopwatch::start();
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let base_settings = config.settings();
            let settings = request_settings(&base_settings, Arc::clone(&warnings), Some(stop));
            let r = render_page(pdf, caches, &settings, config, req);
            if matches!(r, Err(RenderErr::Failed { panicked: true, .. })) {
                *caches = VariantCaches::with_shared(bound_pdf.shared_cache().clone());
                bound_pdf.mark_stuck(stuck_key);
            }
            ExecResult::Render(finish(req, start, r, take_warnings(&warnings)))
        }
        JobKind::FilteredText { page, filter } => {
            let mut settings = config.settings();
            settings.cancelled = Some(Arc::clone(stop));
            let result = match catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_with_cache(pdf, page, &caches.text, &settings, filter))) {
                Ok(res) => res,
                Err(panic) => {
                    *caches = VariantCaches::with_shared(bound_pdf.shared_cache().clone());
                    bound_pdf.mark_stuck(stuck_key);
                    Err(ExtractError::Failed(format!("text extraction crashed on page {}: {}", page.saturating_add(1), panic_message(&panic))))
                }
            };
            ExecResult::FilteredText(result)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn deliver_exec_result(reply: JobReply, result: ExecResult) {
    match (reply, result) {
        (JobReply::Render { sender, .. }, ExecResult::Render(page)) => sender.send(page),
        (JobReply::FilteredText { sender, .. }, ExecResult::FilteredText(text)) => sender.send(text),
        (reply, _) => reply.send_failed("internal render reply mismatch".into()),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
fn maybe_run_test_delay(shared: &RuntimeInner, page: usize, stop: &Arc<AtomicBool>) {
    let delay = *lock(&shared.test_delay);
    if let Some((target_page, duration)) = delay
        && target_page == page
    {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn install_active_slot(shared: &RuntimeInner, worker_id: usize, slot: ActiveSlot) {
    let mut active = lock(&shared.active);
    if active.slots.len() <= worker_id {
        active.slots.resize_with(worker_id + 1, || None);
    }
    if let Some(entry) = active.slots.get_mut(worker_id) {
        *entry = Some(slot);
        active.active_count = active.active_count.saturating_add(1);
        if active.active_count == 1 {
            shared.active_cv.notify_one();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn clear_active_slot(shared: &RuntimeInner, worker_id: usize) -> (Option<JobReply>, bool) {
    let mut active = lock(&shared.active);
    let slot = active.slots.get_mut(worker_id).and_then(Option::take);
    let abandoned = slot.as_ref().is_some_and(|s| s.abandoned);
    if slot.is_some() && !abandoned {
        active.active_count = active.active_count.saturating_sub(1);
    }
    (slot.and_then(|mut s| s.reply.take()), abandoned)
}

#[cfg(not(target_arch = "wasm32"))]
fn pop_unbound(shared: &RuntimeInner) -> PopOutcome {
    let mut state = lock(&shared.queue);
    loop {
        if state.shutdown {
            return PopOutcome::Shutdown;
        }
        let (job, cancelled) = state.pop_best(None, None);
        if !cancelled.is_empty() || job.is_some() {
            drop(state);
            for reply in cancelled {
                reply.send_cancelled();
            }
            if let Some(job) = job {
                return PopOutcome::Job(Box::new(job));
            }
            state = lock(&shared.queue);
            continue;
        }
        state = shared.queue_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn pop_bound_with_ttl(shared: &RuntimeInner, bound_id: PdfId, last_page: Option<usize>) -> PopOutcome {
    let deadline = Instant::now() + shared.idle_cache_ttl;
    let mut state = lock(&shared.queue);
    loop {
        if state.shutdown {
            return PopOutcome::Shutdown;
        }
        if state.evicted.contains(bound_id) {
            return PopOutcome::Evicted;
        }
        let (job, cancelled) = state.pop_best(Some(bound_id), last_page);
        if !cancelled.is_empty() || job.is_some() {
            drop(state);
            for reply in cancelled {
                reply.send_cancelled();
            }
            if let Some(job) = job {
                return PopOutcome::Job(Box::new(job));
            }
            state = lock(&shared.queue);
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return PopOutcome::IdleTimeout;
        };
        if remaining.is_zero() {
            return PopOutcome::IdleTimeout;
        }
        let (guard, wait_res) = shared.queue_cv.wait_timeout(state, remaining).unwrap_or_else(PoisonError::into_inner);
        state = guard;
        if wait_res.timed_out() && state.is_empty() {
            return if state.shutdown { PopOutcome::Shutdown } else { PopOutcome::IdleTimeout };
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum EarlyReply {
    Cancelled(JobReply),
    TimedOut { reply: JobReply, secs: f32 },
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct MonitorActions {
    replies: Vec<EarlyReply>,
    stuck: Vec<(Arc<ParsedPdf>, StuckKey)>,
    overflow_needed: usize,
}

#[cfg(not(target_arch = "wasm32"))]
fn monitor_loop(shared: Arc<RuntimeInner>) {
    loop {
        let mut active = lock(&shared.active);
        while active.active_count == 0 && !active.shutdown {
            active = shared.active_cv.wait(active).unwrap_or_else(PoisonError::into_inner);
        }
        if active.shutdown {
            return;
        }
        let (guard, _) = shared.active_cv.wait_timeout(active, MONITOR_TICK).unwrap_or_else(PoisonError::into_inner);
        active = guard;
        if active.shutdown {
            return;
        }
        let actions = inspect_active_slots(&mut active, shared.stuck_after, shared.unwind_grace);
        drop(active);

        apply_monitor_actions(&shared, actions);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn inspect_active_slots(active: &mut ActiveState, stuck_after: Duration, unwind_grace: Duration) -> MonitorActions {
    let mut actions = MonitorActions::default();
    let now = Instant::now();
    for slot in active.slots.iter_mut().flatten() {
        if slot.abandoned {
            continue;
        }
        if let ActiveStage::Running { timed_out_at: Some(at), .. } = &slot.stage {
            if now.saturating_duration_since(*at) >= unwind_grace {
                slot.abandoned = true;
                active.active_count = active.active_count.saturating_sub(1);
                actions.overflow_needed += 1;
            }
            continue;
        }
        if slot.stop.load(Ordering::Acquire) || slot.cancel.poll_into_flag() {
            slot.stop.store(true, Ordering::Release);
            if let Some(reply) = slot.reply.take() {
                actions.replies.push(EarlyReply::Cancelled(reply));
            }
            continue;
        }
        if let ActiveStage::Running { pdf, stuck_key, started, timed_out_at } = &mut slot.stage
            && now.saturating_duration_since(*started) >= stuck_after
        {
            *timed_out_at = Some(now);
            slot.stop.store(true, Ordering::Release);
            slot.cancel.cancel();
            actions.stuck.push((Arc::clone(pdf), *stuck_key));
            if let Some(reply) = slot.reply.take() {
                actions.replies.push(EarlyReply::TimedOut { reply, secs: stuck_after.as_secs_f32().max(1.0) });
            }
        }
    }
    actions
}

#[cfg(not(target_arch = "wasm32"))]
fn apply_monitor_actions(shared: &Arc<RuntimeInner>, actions: MonitorActions) {
    for (pdf, key) in actions.stuck {
        pdf.mark_stuck(key);
    }
    for early in actions.replies {
        match early {
            EarlyReply::Cancelled(reply) => reply.send_cancelled(),
            EarlyReply::TimedOut { reply, secs } => reply.send_timed_out(secs),
        }
    }
    let swept = lock(&shared.queue).sweep_cancelled();
    for reply in swept {
        reply.send_cancelled();
    }
    for _ in 0..actions.overflow_needed {
        handle_abandoned_worker(shared);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn handle_abandoned_worker(shared: &Arc<RuntimeInner>) {
    let should_spawn = {
        let mut queue = lock(&shared.queue);
        queue.live_workers = queue.live_workers.saturating_sub(1);
        if !queue.shutdown && queue.overflow_spawned < shared.base_workers {
            queue.overflow_spawned += 1;
            true
        } else {
            false
        }
    };
    if should_spawn {
        let worker_id = allocate_worker_slot(shared);
        let inner = Arc::clone(shared);
        match std::thread::Builder::new().name(format!("pdfcraft-render-overflow-{worker_id}")).spawn(move || worker_loop(inner, worker_id)) {
            Ok(handle) => {
                {
                    let mut queue = lock(&shared.queue);
                    queue.live_workers += 1;
                }
                shared.queue_cv.notify_one();
                lock(&shared.threads).push(handle);
                return;
            }
            Err(err) => {
                log::error!("could not spawn overflow render worker {worker_id}: {err}");
            }
        }
    }
    let exhausted = {
        let mut queue = lock(&shared.queue);
        if queue.started && !queue.shutdown && queue.live_workers == 0 { queue.drain_all() } else { Vec::new() }
    };
    for reply in exhausted {
        reply.send_failed("all render workers exceeded their time limits".into());
    }
}

#[cfg(test)]
mod tests {
    use lopdf::dictionary;

    use super::*;
    use crate::{PRINT_TAG, PageRenderer, RenderStatus, Tile};

    fn test_pdf_two_pages() -> Arc<Vec<u8>> {
        let mut doc = lopdf::Document::with_version("1.7");
        let pages = doc.new_object_id();
        let font = doc.add_object(lopdf::dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let make_page = |doc: &mut lopdf::Document, text: &str| {
            let stream = format!("BT /F1 12 Tf 10 40 Td ({text}) Tj ET").into_bytes();
            let contents = doc.add_object(lopdf::Stream::new(lopdf::dictionary! {}, stream));
            doc.add_object(lopdf::dictionary! {
                "Type" => "Page",
                "Parent" => pages,
                "MediaBox" => vec![0.into(), 0.into(), 120.into(), 60.into()],
                "Resources" => lopdf::dictionary! { "Font" => lopdf::dictionary! { "F1" => font } },
                "Contents" => contents,
            })
        };
        let p0 = make_page(&mut doc, "Hello Page One");
        let p1 = make_page(&mut doc, "Hello Page Two");
        doc.objects.insert(
            pages,
            lopdf::dictionary! {
                "Type" => "Pages",
                "Kids" => vec![lopdf::Object::Reference(p0), lopdf::Object::Reference(p1)],
                "Count" => 2,
            }
            .into(),
        );
        let catalog = doc.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        Arc::new(bytes)
    }

    #[test]
    fn runtime_types_are_send_sync_and_priorities_ordered() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RenderRuntime>();
        assert_send_sync::<RenderJobHandle>();
        assert!(RenderPriority::Visible > RenderPriority::VisiblePreview);
        assert!(RenderPriority::VisiblePreview > RenderPriority::Tile);
        assert!(RenderPriority::Tile > RenderPriority::Prefetch);
        assert!(RenderPriority::Prefetch > RenderPriority::Thumbnail);
        assert!(RenderPriority::Thumbnail > RenderPriority::Text);
        assert!(RenderPriority::Text > RenderPriority::Background);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn queue_pops_all_priorities_in_strict_order_ahead_of_affinity() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses test PDF");
        let pdf_id = parsed.id();
        let handle = ParsedPdfHandle::from_parsed(parsed);
        let mut queue = QueueState::default();

        // Push lowest-to-highest, assigning page 0 (matching bound affinity) to low-priority jobs
        // and page 1 to higher-priority jobs to confirm priority strictly outranks affinity.
        let ordered = [
            (RenderPriority::Background, 0usize),
            (RenderPriority::Text, 0),
            (RenderPriority::Thumbnail, 0),
            (RenderPriority::Prefetch, 1),
            (RenderPriority::Tile, 1),
            (RenderPriority::VisiblePreview, 1),
            (RenderPriority::Visible, 1),
        ];
        for (priority, page) in ordered {
            let req = RenderRequest { page, scale: 1.0, tag: priority as u64, ..Default::default() };
            let sender = ReplySender::new(OneShot::new());
            queue.push(
                priority,
                QueuedJob {
                    pdf_id,
                    page,
                    seq: 0,
                    parsed: handle.clone(),
                    config: RenderConfig::default(),
                    kind: JobKind::Render(req),
                    cancel: RenderCancel::none(),
                    stop: Arc::new(AtomicBool::new(false)),
                    reply: JobReply::Render { request: req, sender },
                },
            );
        }

        let mut popped_tags = Vec::new();
        while let (Some(job), cancelled) = queue.pop_best(Some(pdf_id), Some(0)) {
            assert!(cancelled.is_empty());
            if let JobKind::Render(req) = job.kind {
                popped_tags.push(req.tag);
            }
        }
        assert_eq!(
            popped_tags,
            vec![
                RenderPriority::Visible as u64,
                RenderPriority::VisiblePreview as u64,
                RenderPriority::Tile as u64,
                RenderPriority::Prefetch as u64,
                RenderPriority::Thumbnail as u64,
                RenderPriority::Text as u64,
                RenderPriority::Background as u64,
            ]
        );
    }

    #[test]
    fn shared_parsed_pdf_renders_with_zero_reparse() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses test PDF");
        let handle = ParsedPdfHandle::from_parsed(Arc::clone(&parsed));
        let runtime = RenderRuntime::with_workers(2);

        let page0 = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, scale: 1.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(page0.status, RenderStatus::Ok);
        assert!(page0.error.is_none(), "{:?}", page0.error);
        assert_eq!((page0.width, page0.height), (120, 60));

        let text0 = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, kind: RequestKind::Text, scale: 1.0, ..Default::default() },
            RenderPriority::Text,
            RenderCancel::none(),
        );
        assert_eq!(text0.status, RenderStatus::Ok);
        assert!(text0.text.as_deref().is_some_and(|t| t.plain_text().contains("Hello Page One")));

        let filtered = runtime
            .filtered_text_blocking(&handle, RenderConfig::default(), 1, TextFilter::default(), RenderCancel::none())
            .expect("extracts filtered text");
        assert!(filtered.plain_text().contains("Hello Page Two"));

        let stats = runtime.stats();
        assert_eq!(stats.parser_builds, 0, "pre-parsed handle must never re-parse");
        assert_eq!(stats.render_requests, 2);
        assert_eq!(stats.text_interpretations, 2);
    }

    #[test]
    fn cancellation_produces_cancelled_status() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let handle = ParsedPdfHandle::from_parsed(parsed);
        let runtime = RenderRuntime::with_workers(1);
        let req = RenderRequest { page: 0, scale: 1.0, ..Default::default() };

        let cancel = RenderCancel::none();
        cancel.cancel();
        let blocked = runtime.render_blocking(&handle, RenderConfig::default(), req, RenderPriority::Visible, cancel.clone());
        assert_eq!(blocked.status, RenderStatus::Cancelled);
        assert!(blocked.error.is_none());

        let text_err = runtime.filtered_text_blocking(&handle, RenderConfig::default(), 0, TextFilter::default(), cancel);
        assert_eq!(text_err, Err(ExtractError::Cancelled));

        let polled = RenderCancel::from_poll(|| true);
        let submitted = runtime.submit(&handle, RenderConfig::default(), req, RenderPriority::Visible, polled).recv();
        assert_eq!(submitted.status, RenderStatus::Cancelled);
        assert!(submitted.error.is_none());

        let job = runtime.submit(&handle, RenderConfig::default(), req, RenderPriority::Background, RenderCancel::none());
        job.cancel();
        let after_cancel = job.recv();
        assert!(matches!(after_cancel.status, RenderStatus::Cancelled | RenderStatus::Ok));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn eviction_drops_parsed_pdf_strong_count_cleanly() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let pdf_id = parsed.id();
        let handle = ParsedPdfHandle::from_parsed(Arc::clone(&parsed));
        let runtime = RenderRuntime::with_workers(1);

        let page = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, scale: 1.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(page.status, RenderStatus::Ok);
        drop(handle);

        runtime.evict(pdf_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&parsed) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&parsed), 1, "worker must drop bound_pdf immediately on eviction");
    }

    #[test]
    fn inline_mode_matches_worker_mode() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let handle = ParsedPdfHandle::from_parsed(parsed);
        let inline = RenderRuntime::inline();
        let workers = RenderRuntime::with_workers(1);
        let req = RenderRequest { page: 0, scale: 1.0, ..Default::default() };

        let job = inline.submit(&handle, RenderConfig::default(), req, RenderPriority::Visible, RenderCancel::none());
        let a = job.try_recv().expect("inline submit completes immediately");
        assert!(job.try_recv().is_none(), "second try_recv must not fabricate a duplicate");
        let b = workers.render_blocking(&handle, RenderConfig::default(), req, RenderPriority::Visible, RenderCancel::none());
        assert_eq!(a.status, RenderStatus::Ok);
        assert_eq!(b.status, RenderStatus::Ok);
        assert_eq!((a.width, a.height), (b.width, b.height));
        assert_eq!(&a.rgba[..], &b.rgba[..]);

        let text_a = inline.filtered_text_blocking(&handle, RenderConfig::default(), 1, TextFilter::default(), RenderCancel::none()).unwrap();
        let text_b = workers.filtered_text_blocking(&handle, RenderConfig::default(), 1, TextFilter::default(), RenderCancel::none()).unwrap();
        assert_eq!(text_a.plain_text(), text_b.plain_text());

        let cancel = RenderCancel::none();
        cancel.cancel();
        let cancelled = inline.render_blocking(&handle, RenderConfig::default(), req, RenderPriority::Visible, cancel);
        assert_eq!(cancelled.status, RenderStatus::Cancelled);
        assert!(cancelled.error.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lazy_startup_spawns_zero_threads_until_first_job() {
        let runtime = RenderRuntime::new();
        assert!(runtime.inner.spawned_base.get().is_none(), "no worker threads before first job");
        assert!(lock(&runtime.inner.threads).is_empty());

        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let handle = ParsedPdfHandle::from_parsed(parsed);
        let page = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, scale: 1.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(page.status, RenderStatus::Ok);
        assert!(runtime.inner.spawned_base.get().is_some_and(|&n| n > 0));
        assert!(!lock(&runtime.inner.threads).is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn watchdog_timeout_marks_stuck_without_retiring_parsed_pdf() {
        let mut inner = RuntimeInner::new(1);
        inner.stuck_after = Duration::from_millis(40);
        inner.unwind_grace = Duration::from_millis(50);
        *lock(&inner.test_delay) = Some((0, Duration::from_millis(300)));
        let runtime = Arc::new(RenderRuntime { inner: Arc::new(inner) });

        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let handle = ParsedPdfHandle::from_parsed(Arc::clone(&parsed));

        let timed_out = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, scale: 1.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(timed_out.status, RenderStatus::TimedOut);
        assert!(timed_out.error.as_deref().is_some_and(|e| e.contains("took longer")));
        assert!(parsed.is_stuck(StuckKey { page: 0, kind: RequestKind::Pixels }));

        // Other pages on the same ParsedPdf continue rendering with zero re-parse.
        let healthy = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 1, scale: 1.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(healthy.status, RenderStatus::Ok);
        assert_eq!((healthy.width, healthy.height), (120, 60));
        assert_eq!(runtime.stats().parser_builds, 0, "watchdog must never retire ParsedPdf");

        // Retrying the timed-out page fails fast without waiting.
        let skipped = runtime.render_blocking(
            &handle,
            RenderConfig::default(),
            RenderRequest { page: 0, scale: 2.0, ..Default::default() },
            RenderPriority::Visible,
            RenderCancel::none(),
        );
        assert_eq!(skipped.status, RenderStatus::Failed);
        assert!(skipped.error.as_deref().is_some_and(|e| e.contains("skipped earlier")));
    }

    #[test]
    fn page_renderer_from_parsed_and_session_reuse_parsed_pdf() {
        let parsed = ParsedPdf::open(test_pdf_two_pages(), None).expect("parses");
        let mut renderer = PageRenderer::from_parsed(parsed, RenderConfig::default().on_screen());
        assert_eq!(renderer.stats().parser_builds, 0);
        assert_eq!(renderer.page_count(), 2);

        let cancel_flag = Arc::new(AtomicBool::new(true));
        let (p0, preview, cancelled, text) = renderer
            .with_session(|session| {
                let p0 = session.render(RenderRequest { page: 0, scale: 1.0, ..Default::default() }, None);
                let preview = session.render(RenderRequest { page: 0, scale: 1.0, tag: PRINT_TAG, ..Default::default() }, None);
                let cancelled = session.render(RenderRequest { page: 1, scale: 1.0, ..Default::default() }, Some(&cancel_flag));
                let text = session.filtered_text(1, TextFilter::default(), None);
                (p0, preview, cancelled, text)
            })
            .expect("session opens");
        assert_eq!(p0.status, RenderStatus::Ok);
        assert_eq!(preview.status, RenderStatus::Ok);
        assert_eq!(cancelled.status, RenderStatus::Cancelled);
        assert!(text.expect("text extracts").plain_text().contains("Hello Page Two"));
        assert_eq!(renderer.stats().parser_builds, 0);
    }

    fn corner_pdf_40x20() -> Arc<Vec<u8>> {
        let mut doc = lopdf::Document::with_version("1.7");
        let pages = doc.new_object_id();
        let stream = b"1 0 0 rg 0 10 10 10 re f\n0 1 0 rg 30 10 10 10 re f\n0 0 1 rg 0 0 10 10 re f\n1 1 0 rg 30 0 10 10 re f".to_vec();
        let contents = doc.add_object(lopdf::Stream::new(lopdf::dictionary! {}, stream));
        let page = doc.add_object(lopdf::dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 40.into(), 20.into()],
            "Contents" => contents,
        });
        doc.objects.insert(pages, lopdf::dictionary! { "Type" => "Pages", "Kids" => vec![lopdf::Object::Reference(page)], "Count" => 1 }.into());
        let catalog = doc.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        Arc::new(bytes)
    }

    fn pixel_at(page: &RenderedPage, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * page.width + x) * 4) as usize;
        [page.rgba[offset], page.rgba[offset + 1], page.rgba[offset + 2], page.rgba[offset + 3]]
    }

    fn assert_clockwise_turn_matches(upright: &RenderedPage, turned: &RenderedPage, rotation: u16) {
        let (w, h) = (upright.width, upright.height);
        for y in 0..turned.height {
            for x in 0..turned.width {
                let expected = match rotation {
                    90 => pixel_at(upright, y, h - 1 - x),
                    180 => pixel_at(upright, w - 1 - x, h - 1 - y),
                    270 => pixel_at(upright, w - 1 - y, x),
                    _ => pixel_at(upright, x, y),
                };
                assert_eq!(pixel_at(turned, x, y), expected, "rotation {rotation} mismatch at ({x}, {y})");
            }
        }
    }

    #[test]
    fn extra_rotation_swaps_dimensions_and_matches_rotated_tiles() {
        let parsed = ParsedPdf::open(corner_pdf_40x20(), None).expect("parses corner PDF");
        let handle = ParsedPdfHandle::from_parsed(parsed);
        let runtime = RenderRuntime::with_workers(2);
        let render = |extra_rotation, tile| {
            let out = runtime.render_blocking(
                &handle,
                RenderConfig::default(),
                RenderRequest { page: 0, scale: 2.0, tile, extra_rotation, ..Default::default() },
                RenderPriority::Visible,
                RenderCancel::none(),
            );
            assert_eq!(out.status, RenderStatus::Ok, "{:?}", out.error);
            out
        };

        let upright = render(0, None);
        assert_eq!((upright.width, upright.height), (80, 40));

        let mut full_90 = None;
        for rotation in [90_u16, 180, 270] {
            let turned = render(rotation, None);
            let expected_dims = if rotation % 180 == 90 { (40, 80) } else { (80, 40) };
            assert_eq!((turned.width, turned.height), expected_dims, "rotation {rotation}");
            assert_clockwise_turn_matches(&upright, &turned, rotation);
            if rotation == 90 {
                full_90 = Some(turned);
            }
        }

        let full_90 = full_90.expect("90-degree render captured");
        let tile = render(90, Some(Tile { x: 10, y: 25, w: 20, h: 30 }));
        assert_eq!((tile.width, tile.height), (20, 30));
        for y in 0..30 {
            for x in 0..20 {
                assert_eq!(pixel_at(&tile, x, y), pixel_at(&full_90, x + 10, y + 25), "tile mismatch at ({x}, {y})");
            }
        }

        let wrapped = render(450, None);
        assert_eq!((wrapped.width, wrapped.height), (40, 80));
        assert_eq!(&wrapped.rgba[..], &full_90.rgba[..]);

        let invalid = render(45, None);
        assert_eq!((invalid.width, invalid.height), (80, 40));
        assert_eq!(&invalid.rgba[..], &upright.rgba[..]);
    }
}
