use crate::util::hash128;
use crate::{ImageData, InterpreterWarning, LumaData, WarningSinkFn};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Null, ObjRef, Object, Stream};
use kurbo::Affine;
use std::any::{Any, TypeId};
use std::cell::Cell;
#[cfg(not(target_arch = "wasm32"))]
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, PoisonError};
use std::sync::{Arc, Mutex};

type CacheMap = HashMap<u128, Option<Box<dyn Any + Send + Sync>>>;
/// The objects read from a document, by key. PdfCraft patch (48): the second field counts the
/// ICC profiles read through it ([`Cache::icc_profile_reads`]). PdfCraft patch (80): the third
/// counts the `/Indexed` lookup tables read ([`Cache::indexed_lookup_reads`]).
#[derive(Clone)]
pub(crate) struct Cache(Arc<Mutex<CacheMap>>, Arc<AtomicUsize>, Arc<AtomicUsize>);
impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    pub(crate) fn new() -> Self {
        Self(
            Arc::new(Mutex::new(HashMap::new())),
            Arc::default(),
            Arc::default(),
        )
    }

    /// PdfCraft patch (48): count one ICC profile read, the colour space of an `/ICCBased`
    /// profile no entry held yet being built from it.
    pub(crate) fn count_icc_profile_read(&self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }

    /// PdfCraft patch (48): how many ICC profiles were read through this cache.
    pub(crate) fn icc_profile_reads(&self) -> usize {
        self.1.load(Ordering::Relaxed)
    }

    /// PdfCraft patch (80): count one `/Indexed` lookup table read (a stream decoded or a
    /// string copied).
    pub(crate) fn count_indexed_lookup_read(&self) {
        self.2.fetch_add(1, Ordering::Relaxed);
    }

    /// PdfCraft patch (80): how many `/Indexed` lookup tables were read through this cache.
    pub(crate) fn indexed_lookup_reads(&self) -> usize {
        self.2.load(Ordering::Relaxed)
    }

    pub(crate) fn get_or_insert_with<T: Clone + Send + Sync + 'static>(
        &self,
        id: u128,
        f: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let Ok(mut locked) = self.0.lock() else {
            return f();
        };

        // We can't use `get_or_insert_with` here, because if the closure makes another access to the
        // cache, we end up with a deadlock.
        match locked.entry(id) {
            Entry::Occupied(o) => o
                .get()
                .as_ref()
                .and_then(|val| val.downcast_ref::<T>().cloned()),
            Entry::Vacant(_) => {
                drop(locked);
                let val = f();
                if let Ok(mut locked) = self.0.lock() {
                    if locked.len() >= 2048 {
                        locked.clear();
                    }
                    locked.insert(
                        id,
                        val.clone()
                            .map(|val| Box::new(val) as Box<dyn Any + Send + Sync>),
                    );
                }

                val
            }
        }
    }
}

/// Default byte budget for decoded images in [`SharedDecodeCache`]: 24 MiB on desktop
/// (fits a 2400×3200 RGB scan page at ~22 MiB during zoomed tile panning), 16 MiB on WebAssembly.
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_DECODED_IMAGE_BYTES: usize = 24 << 20;
#[cfg(target_arch = "wasm32")]
const DEFAULT_DECODED_IMAGE_BYTES: usize = 16 << 20;

/// Default byte budget for decoded content streams in [`SharedDecodeCache`] (4 MiB).
const DEFAULT_DECODED_CONTENT_BYTES: usize = 4 << 20;

type ExtensionMap = Vec<(TypeId, Arc<dyn Any + Send + Sync>)>;

/// Thread-safe cache of decoded image pixels and decoded content streams shared across
/// [`InterpreterCache`](crate::InterpreterCache) instances and render workers.
///
/// Image entries store shared [`Arc`] pixel buffers (avoiding deep copies on hits), evict in
/// least-recently-used order, and deduplicate concurrent decodes of the same image on desktop
/// targets.
#[derive(Clone)]
pub struct SharedDecodeCache {
    pub(crate) images: DecodedImageCache,
    content: DecodedContentCache,
    extensions: Arc<Mutex<ExtensionMap>>,
}

impl Default for SharedDecodeCache {
    fn default() -> Self {
        Self::new(DEFAULT_DECODED_IMAGE_BYTES)
    }
}

impl SharedDecodeCache {
    /// Create a new shared decode cache with an image pixel budget of `max_image_bytes` and a
    /// bounded 4 MiB content-stream cache.
    pub fn new(max_image_bytes: usize) -> Self {
        Self {
            images: DecodedImageCache::with_budget(max_image_bytes),
            content: DecodedContentCache::new(DEFAULT_DECODED_CONTENT_BYTES),
            extensions: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Drops all cached decoded images, content streams, and extensions to reclaim memory.
    pub fn clear(&self) {
        self.images.clear();
        self.content.clear();
        if let Ok(mut locked) = self.extensions.lock() {
            locked.clear();
        }
    }

    /// Return the cached decoded content stream for `key`, or decode and cache it via `f`.
    ///
    /// Streams larger than `max_entry_bytes` (or the 16 MiB content cache budget) are returned
    /// without evicting existing entries.
    pub fn get_or_insert_content(
        &self,
        key: u128,
        max_entry_bytes: usize,
        f: impl FnOnce() -> Option<Arc<[u8]>>,
    ) -> Option<Arc<[u8]>> {
        self.content.get_or_insert_with(key, max_entry_bytes, f)
    }

    /// Returns a shared extension value stored in this cache, initializing it once on first use.
    pub fn get_or_init_ext<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        let tid = TypeId::of::<T>();
        if let Ok(locked) = self.extensions.lock()
            && let Some((_, existing)) = locked.iter().find(|(id, _)| *id == tid)
            && let Ok(typed) = Arc::clone(existing).downcast::<T>()
        {
            return typed;
        }
        let created = Arc::new(init());
        if let Ok(mut locked) = self.extensions.lock() {
            if let Some((_, existing)) = locked.iter().find(|(id, _)| *id == tid)
                && let Ok(typed) = Arc::clone(existing).downcast::<T>()
            {
                return typed;
            }
            let erased: Arc<dyn Any + Send + Sync> = created.clone();
            locked.push((tid, erased));
        }
        created
    }
}

/// Bounded LRU cache of decoded content-stream byte slices.
#[derive(Clone)]
struct DecodedContentCache {
    inner: Arc<Mutex<DecodedContentCacheInner>>,
}

struct ContentEntry {
    data: Arc<[u8]>,
    seq: u64,
}

struct DecodedContentCacheInner {
    map: HashMap<u128, ContentEntry>,
    lru: BTreeMap<u64, u128>,
    access_seq: u64,
    bytes: usize,
    max_bytes: usize,
}

impl DecodedContentCacheInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            lru: BTreeMap::new(),
            access_seq: 0,
            bytes: 0,
            max_bytes,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        if self.access_seq == 0 {
            self.map.clear();
            self.lru.clear();
            self.bytes = 0;
            self.access_seq = 1;
        }
        self.access_seq
    }

    fn get_and_touch(&mut self, key: u128) -> Option<Arc<[u8]>> {
        let (data, old_seq) = {
            let entry = self.map.get(&key)?;
            (Arc::clone(&entry.data), entry.seq)
        };
        self.lru.remove(&old_seq);
        let new_seq = self.next_seq();
        if let Some(entry) = self.map.get_mut(&key) {
            entry.seq = new_seq;
            self.lru.insert(new_seq, key);
        }
        Some(data)
    }

    fn insert(&mut self, key: u128, data: Arc<[u8]>) -> Arc<[u8]> {
        if let Some(existing) = self.get_and_touch(key) {
            return existing;
        }
        let size = data.len();
        if self.max_bytes == 0 || size > self.max_bytes {
            return data;
        }
        while self.bytes.saturating_add(size) > self.max_bytes {
            let Some((_, oldest_key)) = self.lru.pop_first() else {
                self.bytes = 0;
                break;
            };
            if let Some(removed) = self.map.remove(&oldest_key) {
                self.bytes = self.bytes.saturating_sub(removed.data.len());
            }
        }
        let seq = self.next_seq();
        self.bytes = self.bytes.saturating_add(size);
        self.lru.insert(seq, key);
        self.map.insert(
            key,
            ContentEntry {
                data: Arc::clone(&data),
                seq,
            },
        );
        data
    }
}

impl DecodedContentCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(DecodedContentCacheInner::new(max_bytes))),
        }
    }

    fn get_or_insert_with(
        &self,
        key: u128,
        max_entry_bytes: usize,
        f: impl FnOnce() -> Option<Arc<[u8]>>,
    ) -> Option<Arc<[u8]>> {
        match self.inner.lock() {
            Ok(mut locked) => {
                if let Some(hit) = locked.get_and_touch(key) {
                    return Some(hit);
                }
            }
            Err(_) => return f(),
        }

        let data = f()?;
        if data.len() > max_entry_bytes {
            return Some(data);
        }
        match self.inner.lock() {
            Ok(mut locked) => Some(locked.insert(key, data)),
            Err(_) => Some(data),
        }
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.inner.lock().map(|l| l.bytes).unwrap_or(0)
    }

    fn clear(&self) {
        if let Ok(mut locked) = self.inner.lock() {
            locked.map.clear();
            locked.lru.clear();
            locked.bytes = 0;
        }
    }
}

/// PdfCraft patch: a byte-budgeted LRU cache of decoded images, keyed by everything a decode reads
/// ([`DecodedImageKey`]). Image-heavy pages decode thousands of images; without this every tile
/// and every scale decodes them all again. Entries hold [`Arc`]-shared pixels, so hits do not
/// copy pixel buffers; when an insert would pass the budget, only the least-recently-used entries
/// are evicted until the new entry fits, and an image larger than the whole budget is never kept.
/// A poisoned lock decodes without the cache.
///
/// PdfCraft patch (91): a decode that fails is kept too, as the warnings it reported, so an
/// image drawn again and again that doesn't decode (damaged data, a JPX or JBIG2 stream its
/// decoder refuses) isn't decoded again at every draw: a later draw reports the same warnings
/// and gets nothing, as the decode did. A failure counts [`FAILED_DECODE_BYTES`] towards the
/// budget, so failures can't grow the map without bound either. A failure that may come from
/// what the page had left (its JBIG2 allowance, `ContentTruncated`) isn't kept: another page,
/// or the same page drawn again, starts with a fresh allowance. One that left out a JBIG2 mask
/// for a limit its stream reaches by itself is kept, with the image it takes along (patch 73,
/// [`note_stream_limited`]): decoding them again would only refuse them again, and an image of
/// any size under such a mask was decoded again at every draw.
#[derive(Clone)]
pub(crate) struct DecodedImageCache {
    inner: Arc<Mutex<DecodedImageCacheInner>>,
    /// Whether the render this handle serves is a preview (`InterpreterSettings::preview`).
    /// Part of every key, so a preview's entries are never handed to a final render.
    pub(crate) preview: bool,
}

/// PdfCraft patch: what a decoded image depends on. Two images share an entry only when all of
/// it is equal:
/// - where the stream's dictionary lies in the document's data (`dict_at`, `dict_len`): a
///   stream's data follows its dictionary, so this tells apart streams whose dictionaries are
///   byte for byte the same (two uncompressed images of one size), which `dict_hash` alone
///   would not; the data stays put for as long as the document (and so this cache) lives;
/// - the dictionary's bytes (`dict_hash`: `/Decode`, `/ColorSpace`, `/SMask`, `/Mask`,
///   `/BitsPerComponent`, filters, …) and its object (`obj`: the decryption key depends on it);
/// - whether it is decoded as a mask, a stencil mask, raster or mask output, interpolation,
///   the decode target size (only for an image a JPX stream decodes, which is the only
///   decode that reads it: PdfCraft patch 32), and preview or final quality;
/// - the default colour space drawn in place of the image's device space, if any (the cache
///   key of its object, PdfCraft patch 38): the same image can be drawn by resources with a
///   `/DefaultRGB` and by resources without one.
///
/// A transfer function (graphics state `/TR`) also changes the pixels and has no cheap key, so
/// an image drawn under one is not cached; neither is an inline image, whose dictionary lives in
/// a content stream and whose colour space can be a name resolved through the resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DecodedImageKey {
    pub(crate) mask_output: bool,
    pub(crate) dict_at: usize,
    pub(crate) dict_len: usize,
    pub(crate) dict_hash: u128,
    pub(crate) obj: Option<(i32, i32)>,
    pub(crate) is_mask: bool,
    pub(crate) is_stencil_mask: bool,
    pub(crate) interpolate: bool,
    pub(crate) default_space: Option<u128>,
    pub(crate) target: Option<(u32, u32)>,
    pub(crate) preview: bool,
    /// PdfCraft patch (82): the size a soft mask far larger than where it is drawn was averaged
    /// down to (`ImageXObject::decoded_soft_mask`), `None` for a mask kept at its own size.
    pub(crate) shrunk_to: Option<(u32, u32)>,
}

/// PdfCraft patch (91): what the budget charges for a failed decode, about what its key and
/// entry take in the map.
const FAILED_DECODE_BYTES: usize = 128;

std::thread_local! {
    static LEFT_OUT_BY_STREAM_LIMIT: Cell<bool> = const { Cell::new(false) };
}

#[cfg(not(target_arch = "wasm32"))]
std::thread_local! {
    /// Keys currently being decoded on this thread so cyclic `/SMask` or re-entrant lookups
    /// bypass single-flight waiting and never self-deadlock.
    static ACTIVE_DECODES: RefCell<Vec<DecodedImageKey>> = const { RefCell::new(Vec::new()) };
}

/// PdfCraft patch (73): note, wherever a decode reports `ContentTruncated` for an image or a kept
/// failure replays it, whether that left out a JBIG2 mask for a limit its stream reaches by itself
/// (`hayro_syntax::jbig2_limited_by_stream`): its failure, and the failure of the image it takes
/// along, is then the stream's to keep, since decoding it again refuses it again.
pub(crate) fn note_stream_limited(limited: bool) {
    LEFT_OUT_BY_STREAM_LIMIT.with(|left_out| left_out.set(limited));
}

fn stream_limited() -> bool {
    LEFT_OUT_BY_STREAM_LIMIT.with(Cell::get)
}

/// Typed decoded payload stored in [`DecodedImageCache`].
#[derive(Clone)]
pub(crate) enum CachedDecode {
    /// Decoded raster color channels and optional alpha channel.
    Raster {
        image: Arc<ImageData>,
        alpha: Option<Arc<LumaData>>,
    },
    /// Decoded single-channel luma/mask data.
    Luma(Arc<LumaData>),
    /// PdfCraft patch (91): the decode failed, reporting these warnings ([`warning_bit`] flags)
    /// and whether a stream-inherent JBIG2 limit caused `ContentTruncated`.
    Failed { warnings: u8, stream_limited: bool },
}

fn image_data_bytes(image: &ImageData) -> usize {
    match image {
        ImageData::Rgb(d) => (d.width as usize)
            .saturating_mul(d.height as usize)
            .saturating_mul(3),
        ImageData::Luma(d) => (d.width as usize).saturating_mul(d.height as usize),
    }
}

fn luma_data_bytes(luma: &LumaData) -> usize {
    (luma.width as usize).saturating_mul(luma.height as usize)
}

impl CachedDecode {
    fn byte_size(&self) -> usize {
        match self {
            Self::Raster { image, alpha } => {
                let alpha_bytes = alpha.as_deref().map_or(0, luma_data_bytes);
                image_data_bytes(image).saturating_add(alpha_bytes)
            }
            Self::Luma(luma) => luma_data_bytes(luma),
            Self::Failed { .. } => FAILED_DECODE_BYTES,
        }
    }

    fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// PdfCraft patch (91): `warning` as a flag in a set of warnings.
fn warning_bit(warning: InterpreterWarning) -> u8 {
    match warning {
        InterpreterWarning::UnsupportedFont => 1,
        InterpreterWarning::ImageDecodeFailure => 2,
        InterpreterWarning::ContentTruncated => 4,
    }
}

/// PdfCraft patch (91): the warnings in a set of [`warning_bit`] flags.
fn warnings_in(bits: u8) -> impl Iterator<Item = InterpreterWarning> {
    [
        InterpreterWarning::UnsupportedFont,
        InterpreterWarning::ImageDecodeFailure,
        InterpreterWarning::ContentTruncated,
    ]
    .into_iter()
    .filter(move |warning| bits & warning_bit(*warning) != 0)
}

fn replay_cached(cached: CachedDecode, sink: &WarningSinkFn) -> Option<CachedDecode> {
    match cached {
        CachedDecode::Failed {
            warnings,
            stream_limited,
        } => {
            note_stream_limited(stream_limited);
            for warning in warnings_in(warnings) {
                sink(warning);
            }
            None
        }
        other => Some(other),
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum InFlightState {
    Decoding,
    Done(Option<CachedDecode>),
}

#[cfg(not(target_arch = "wasm32"))]
struct InFlightSlot {
    state: Mutex<InFlightState>,
    ready: Condvar,
    #[cfg(test)]
    waiters: AtomicUsize,
}

#[cfg(not(target_arch = "wasm32"))]
impl InFlightSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState::Decoding),
            ready: Condvar::new(),
            #[cfg(test)]
            waiters: AtomicUsize::new(0),
        }
    }

    fn wait(&self) -> Option<CachedDecode> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        self.waiters.fetch_add(1, Ordering::Release);
        loop {
            match &*guard {
                InFlightState::Decoding => {
                    guard = self
                        .ready
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                InFlightState::Done(outcome) => return outcome.clone(),
            }
        }
    }

    fn finish(&self, outcome: Option<CachedDecode>) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = InFlightState::Done(outcome);
        self.ready.notify_all();
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ActiveDecodeGuard {
    key: DecodedImageKey,
}

#[cfg(not(target_arch = "wasm32"))]
impl ActiveDecodeGuard {
    fn push(key: DecodedImageKey) -> Self {
        ACTIVE_DECODES.with(|stack| {
            if let Ok(mut s) = stack.try_borrow_mut() {
                s.push(key);
            }
        });
        Self { key }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ActiveDecodeGuard {
    fn drop(&mut self) {
        ACTIVE_DECODES.with(|stack| {
            if let Ok(mut s) = stack.try_borrow_mut()
                && let Some(pos) = s.iter().rposition(|k| *k == self.key)
            {
                s.remove(pos);
            }
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_active_on_current_thread(key: &DecodedImageKey) -> bool {
    ACTIVE_DECODES.with(|stack| stack.try_borrow().is_ok_and(|s| s.contains(key)))
}

#[cfg(not(target_arch = "wasm32"))]
struct InFlightGuard<'a> {
    inner: &'a Mutex<DecodedImageCacheInner>,
    key: DecodedImageKey,
    slot: Option<Arc<InFlightSlot>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl InFlightGuard<'_> {
    fn take_slot_under_lock(
        mut self,
        locked: &mut DecodedImageCacheInner,
    ) -> Option<Arc<InFlightSlot>> {
        let slot = self.slot.take()?;
        locked.remove_in_flight(&self.key, &slot);
        Some(slot)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            if let Ok(mut locked) = self.inner.lock() {
                locked.remove_in_flight(&self.key, &slot);
            }
            slot.finish(None);
        }
    }
}

struct ImageCacheEntry {
    value: CachedDecode,
    bytes: usize,
    seq: u64,
}

struct DecodedImageCacheInner {
    map: HashMap<DecodedImageKey, ImageCacheEntry>,
    lru: BTreeMap<u64, DecodedImageKey>,
    access_seq: u64,
    bytes: usize,
    max_bytes: usize,
    /// PdfCraft patch (32): how many keyed decodes ran (cache misses).
    decodes: usize,
    /// PdfCraft patch (82): how many of `decodes` were of masks (keys with `mask_output`).
    mask_decodes: usize,
    #[cfg(not(target_arch = "wasm32"))]
    in_flight: HashMap<DecodedImageKey, Arc<InFlightSlot>>,
}

impl DecodedImageCacheInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            lru: BTreeMap::new(),
            access_seq: 0,
            bytes: 0,
            max_bytes,
            decodes: 0,
            mask_decodes: 0,
            #[cfg(not(target_arch = "wasm32"))]
            in_flight: HashMap::new(),
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        if self.access_seq == 0 {
            self.map.clear();
            self.lru.clear();
            self.bytes = 0;
            self.access_seq = 1;
        }
        self.access_seq
    }

    fn get_and_touch(&mut self, key: DecodedImageKey) -> Option<CachedDecode> {
        let (value, old_seq) = {
            let entry = self.map.get(&key)?;
            (entry.value.clone(), entry.seq)
        };
        self.lru.remove(&old_seq);
        let new_seq = self.next_seq();
        if let Some(entry) = self.map.get_mut(&key) {
            entry.seq = new_seq;
            self.lru.insert(new_seq, key);
        }
        Some(value)
    }

    fn insert_or_keep(&mut self, key: DecodedImageKey, value: CachedDecode) -> CachedDecode {
        // Keep the first decoded copy if another thread populated `key` meanwhile.
        if let Some(existing) = self.map.get(&key)
            && (!existing.value.is_failed() || value.is_failed())
            && let Some(touched) = self.get_and_touch(key)
        {
            return touched;
        }

        let size = value.byte_size();
        if self.max_bytes == 0 || size > self.max_bytes {
            return value;
        }

        // Replace an earlier failure with a successful decode, reclaiming its bytes first.
        if let Some(old) = self.map.remove(&key) {
            self.lru.remove(&old.seq);
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }

        while self.bytes.saturating_add(size) > self.max_bytes {
            let Some((_, oldest_key)) = self.lru.pop_first() else {
                self.bytes = 0;
                break;
            };
            if let Some(removed) = self.map.remove(&oldest_key) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }

        let seq = self.next_seq();
        self.bytes = self.bytes.saturating_add(size);
        self.lru.insert(seq, key);
        self.map.insert(
            key,
            ImageCacheEntry {
                value: value.clone(),
                bytes: size,
                seq,
            },
        );
        value
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn remove_in_flight(&mut self, key: &DecodedImageKey, slot: &Arc<InFlightSlot>) {
        if self
            .in_flight
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, slot))
        {
            self.in_flight.remove(key);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum AcquireOutcome<'a> {
    Hit(Option<CachedDecode>),
    Poisoned,
    Decode {
        in_flight: Option<InFlightGuard<'a>>,
        _active: Option<ActiveDecodeGuard>,
    },
}

#[cfg(target_arch = "wasm32")]
enum AcquireOutcome {
    Hit(Option<CachedDecode>),
    Poisoned,
    Decode,
}

fn prepare_store(val: Option<CachedDecode>, reported: u8) -> Option<CachedDecode> {
    let truncated = reported & warning_bit(InterpreterWarning::ContentTruncated) != 0;
    match val {
        Some(decoded) => Some(decoded),
        // A failure the page's JBIG2 allowance may have caused isn't the image's to keep, nor
        // one a JBIG2 decode's work did, which may be the page's too.
        None if hayro_syntax::page_jbig2_work_spent() || (truncated && !stream_limited()) => None,
        // Here only when a limit of its stream refused the mask that left it out (above).
        None => Some(CachedDecode::Failed {
            warnings: reported,
            stream_limited: truncated,
        }),
    }
}

fn record_decode(
    sink: &WarningSinkFn,
    decode: impl FnOnce(&WarningSinkFn) -> Option<CachedDecode>,
) -> (Option<CachedDecode>, u8) {
    let reported = Arc::new(AtomicU8::new(0));
    let recording: WarningSinkFn = {
        let (reported, sink) = (Arc::clone(&reported), Arc::clone(sink));
        Arc::new(move |warning| {
            reported.fetch_or(warning_bit(warning), Ordering::Relaxed);
            sink(warning);
        })
    };
    let val = decode(&recording);
    (val, reported.load(Ordering::Relaxed))
}

impl DecodedImageCache {
    pub(crate) fn with_budget(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(DecodedImageCacheInner::new(max_bytes))),
            preview: false,
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut locked) = self.inner.lock() {
            locked.map.clear();
            locked.lru.clear();
            locked.bytes = 0;
        }
    }

    /// PdfCraft patch (32): how many decodes the cache was asked to keep (its misses), for
    /// diagnostics and tests. 0 when the lock is poisoned.
    pub(crate) fn decodes(&self) -> usize {
        self.inner.lock().map(|locked| locked.decodes).unwrap_or(0)
    }

    /// PdfCraft patch (82): how many of [`Self::decodes`] were of soft masks and `/Mask` images,
    /// for tests. 0 when the lock is poisoned.
    pub(crate) fn mask_decodes(&self) -> usize {
        self.inner
            .lock()
            .map(|locked| locked.mask_decodes)
            .unwrap_or(0)
    }

    /// The same cache, for a preview (`true`) or a final render.
    pub(crate) fn for_render(&self, preview: bool) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            preview,
        }
    }

    /// Decode or fetch a cached raster image (`ImageData` plus optional alpha `LumaData`).
    pub(crate) fn get_or_insert_raster(
        &self,
        key: Option<DecodedImageKey>,
        sink: &WarningSinkFn,
        f: impl FnOnce(&WarningSinkFn) -> Option<(Arc<ImageData>, Option<Arc<LumaData>>)>,
    ) -> Option<(Arc<ImageData>, Option<Arc<LumaData>>)> {
        let Some(key) = key else {
            return f(sink);
        };
        let entry = self.get_or_insert_entry(key, sink, |rec| {
            f(rec).map(|(image, alpha)| CachedDecode::Raster { image, alpha })
        })?;
        match entry {
            CachedDecode::Raster { image, alpha } => Some((image, alpha)),
            CachedDecode::Luma(_) | CachedDecode::Failed { .. } => None,
        }
    }

    /// Decode or fetch a cached single-channel luma/mask image.
    pub(crate) fn get_or_insert_luma(
        &self,
        key: Option<DecodedImageKey>,
        sink: &WarningSinkFn,
        f: impl FnOnce(&WarningSinkFn) -> Option<Arc<LumaData>>,
    ) -> Option<Arc<LumaData>> {
        let Some(key) = key else {
            return f(sink);
        };
        let entry = self.get_or_insert_entry(key, sink, |rec| f(rec).map(CachedDecode::Luma))?;
        match entry {
            CachedDecode::Luma(luma) => Some(luma),
            CachedDecode::Raster { .. } | CachedDecode::Failed { .. } => None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn acquire_or_hit(&self, key: DecodedImageKey, sink: &WarningSinkFn) -> AcquireOutcome<'_> {
        let reentrant = is_active_on_current_thread(&key);
        loop {
            let wait_slot = match self.inner.lock() {
                Ok(mut locked) => {
                    if let Some(hit) = locked.get_and_touch(key) {
                        return AcquireOutcome::Hit(replay_cached(hit, sink));
                    }
                    if !reentrant
                        && let Some(existing_slot) = locked.in_flight.get(&key)
                    {
                        Arc::clone(existing_slot)
                    } else {
                        let (in_flight, active) = if reentrant {
                            (None, None)
                        } else {
                            let slot = Arc::new(InFlightSlot::new());
                            locked.in_flight.insert(key, Arc::clone(&slot));
                            (
                                Some(InFlightGuard {
                                    inner: &self.inner,
                                    key,
                                    slot: Some(slot),
                                }),
                                Some(ActiveDecodeGuard::push(key)),
                            )
                        };
                        return AcquireOutcome::Decode {
                            in_flight,
                            _active: active,
                        };
                    }
                }
                Err(_) => return AcquireOutcome::Poisoned,
            };

            if let Some(completed) = wait_slot.wait() {
                return AcquireOutcome::Hit(replay_cached(completed, sink));
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn acquire_or_hit(&self, key: DecodedImageKey, sink: &WarningSinkFn) -> AcquireOutcome {
        match self.inner.lock() {
            Ok(mut locked) => {
                if let Some(hit) = locked.get_and_touch(key) {
                    AcquireOutcome::Hit(replay_cached(hit, sink))
                } else {
                    AcquireOutcome::Decode
                }
            }
            Err(_) => AcquireOutcome::Poisoned,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn get_or_insert_entry(
        &self,
        key: DecodedImageKey,
        sink: &WarningSinkFn,
        decode: impl FnOnce(&WarningSinkFn) -> Option<CachedDecode>,
    ) -> Option<CachedDecode> {
        match self.acquire_or_hit(key, sink) {
            AcquireOutcome::Hit(hit) => hit,
            AcquireOutcome::Poisoned => decode(sink),
            AcquireOutcome::Decode { in_flight, _active } => {
                let (val, reported) = record_decode(sink, decode);
                self.commit_decode(key, val, reported, in_flight)
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn get_or_insert_entry(
        &self,
        key: DecodedImageKey,
        sink: &WarningSinkFn,
        decode: impl FnOnce(&WarningSinkFn) -> Option<CachedDecode>,
    ) -> Option<CachedDecode> {
        match self.acquire_or_hit(key, sink) {
            AcquireOutcome::Hit(hit) => hit,
            AcquireOutcome::Poisoned => decode(sink),
            AcquireOutcome::Decode => {
                let (val, reported) = record_decode(sink, decode);
                self.commit_decode(key, val, reported)
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn commit_decode(
        &self,
        key: DecodedImageKey,
        val: Option<CachedDecode>,
        reported: u8,
        in_flight: Option<InFlightGuard<'_>>,
    ) -> Option<CachedDecode> {
        let to_store = prepare_store(val, reported);

        let Ok(mut locked) = self.inner.lock() else {
            return to_store.filter(|entry| !entry.is_failed());
        };
        locked.decodes = locked.decodes.saturating_add(1);
        if key.mask_output {
            locked.mask_decodes = locked.mask_decodes.saturating_add(1);
        }
        let final_entry = to_store.map(|entry| locked.insert_or_keep(key, entry));
        let slot = in_flight.and_then(|guard| guard.take_slot_under_lock(&mut locked));
        drop(locked);

        let return_val = final_entry
            .as_ref()
            .filter(|entry| !entry.is_failed())
            .cloned();
        if let Some(slot) = slot {
            slot.finish(final_entry);
        }
        return_val
    }

    #[cfg(target_arch = "wasm32")]
    fn commit_decode(
        &self,
        key: DecodedImageKey,
        val: Option<CachedDecode>,
        reported: u8,
    ) -> Option<CachedDecode> {
        let to_store = prepare_store(val, reported);

        let Ok(mut locked) = self.inner.lock() else {
            return to_store.filter(|entry| !entry.is_failed());
        };
        locked.decodes = locked.decodes.saturating_add(1);
        if key.mask_output {
            locked.mask_decodes = locked.mask_decodes.saturating_add(1);
        }
        let final_entry = to_store.map(|entry| locked.insert_or_keep(key, entry));
        final_entry.filter(|entry| !entry.is_failed())
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn in_flight_waiters(&self, key: &DecodedImageKey) -> usize {
        self.inner
            .lock()
            .ok()
            .and_then(|l| {
                l.in_flight
                    .get(key)
                    .map(|s| s.waiters.load(Ordering::Acquire))
            })
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.inner.lock().map(|l| l.bytes).unwrap_or(0)
    }
}

/// A trait for objects that can generate a unique cache key.
pub trait CacheKey {
    /// Returns the cache key for this object.
    fn cache_key(&self) -> u128;
}

impl<T: CacheKey, U: CacheKey> CacheKey for (T, U) {
    fn cache_key(&self) -> u128 {
        hash128(&(self.0.cache_key(), self.1.cache_key()))
    }
}

impl CacheKey for Dict<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.data())
    }
}

impl CacheKey for Stream<'_> {
    fn cache_key(&self) -> u128 {
        self.dict().cache_key()
    }
}

impl CacheKey for Null {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for bool {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for hayro_syntax::object::Number {
    fn cache_key(&self) -> u128 {
        hash128(&self.as_f64().to_bits())
    }
}

impl CacheKey for hayro_syntax::object::String<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.as_ref())
    }
}

impl CacheKey for Name<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for Array<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.data())
    }
}

impl CacheKey for Object<'_> {
    fn cache_key(&self) -> u128 {
        match self {
            Object::Null(n) => n.cache_key(),
            Object::Boolean(b) => b.cache_key(),
            Object::Number(n) => n.cache_key(),
            Object::String(s) => s.cache_key(),
            Object::Name(n) => n.cache_key(),
            Object::Dict(d) => d.cache_key(),
            Object::Array(a) => a.cache_key(),
            Object::Stream(s) => s.cache_key(),
        }
    }
}

impl CacheKey for ObjRef {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl<T: CacheKey> CacheKey for MaybeRef<T> {
    fn cache_key(&self) -> u128 {
        match self {
            Self::Ref(r) => r.cache_key(),
            Self::NotRef(o) => o.cache_key(),
        }
    }
}

impl CacheKey for Affine {
    fn cache_key(&self) -> u128 {
        let c = self.as_coeffs();
        hash128(&[
            c[0].to_bits(),
            c[1].to_bits(),
            c[2].to_bits(),
            c[3].to_bits(),
            c[4].to_bits(),
            c[5].to_bits(),
        ])
    }
}

impl CacheKey for u128 {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

#[cfg(test)]
mod tests {
    use super::{DecodedContentCache, DecodedImageKey, SharedDecodeCache};
    use crate::{ImageData, LumaData, RgbData, WarningSinkFn};
    use std::sync::Arc;
    #[cfg(not(target_arch = "wasm32"))]
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn noop_sink() -> WarningSinkFn {
        Arc::new(|_| {})
    }

    fn key(id: usize, mask_output: bool) -> DecodedImageKey {
        DecodedImageKey {
            mask_output,
            dict_at: id,
            dict_len: 16,
            dict_hash: id as u128,
            obj: Some((id as i32, 0)),
            is_mask: mask_output,
            is_stencil_mask: false,
            interpolate: false,
            default_space: None,
            target: None,
            preview: false,
            shrunk_to: None,
        }
    }

    fn luma(width: u32, height: u32, fill: u8) -> Arc<LumaData> {
        Arc::new(LumaData {
            data: vec![fill; (width * height) as usize],
            width,
            height,
            interpolate: false,
            one_bit: false,
            scale_factors: (1.0, 1.0),
        })
    }

    fn rgb_image(width: u32, height: u32, fill: u8) -> Arc<ImageData> {
        Arc::new(ImageData::Rgb(RgbData {
            data: vec![fill; (width * height * 3) as usize],
            width,
            height,
            interpolate: false,
            one_bit: false,
            scale_factors: (1.0, 1.0),
        }))
    }

    #[test]
    fn shared_decode_cache_traits() {
        fn assert_traits<T: Clone + Send + Sync + Default>() {}
        assert_traits::<SharedDecodeCache>();
    }

    #[test]
    fn lru_evicts_oldest_and_keeps_recently_used() {
        // Budget fits two 10x10 luma images (200 bytes total).
        let shared = SharedDecodeCache::new(200);
        let cache = &shared.images;
        let sink = noop_sink();
        let (k_a, k_b, k_c, k_big) = (key(1, true), key(2, true), key(3, true), key(4, true));

        let a = cache
            .get_or_insert_luma(Some(k_a), &sink, |_| Some(luma(10, 10, 1)))
            .expect("decodes A");
        let _b = cache
            .get_or_insert_luma(Some(k_b), &sink, |_| Some(luma(10, 10, 2)))
            .expect("decodes B");
        assert_eq!(cache.bytes(), 200);

        // Touch A so B becomes the least-recently-used entry.
        let mut decoded_a_again = false;
        let a_hit = cache
            .get_or_insert_luma(Some(k_a), &sink, |_| {
                decoded_a_again = true;
                Some(luma(10, 10, 9))
            })
            .expect("hits A");
        assert!(!decoded_a_again);
        assert!(Arc::ptr_eq(&a, &a_hit));

        // Inserting C (100 bytes) evicts B while keeping A and C.
        let c = cache
            .get_or_insert_luma(Some(k_c), &sink, |_| Some(luma(10, 10, 3)))
            .expect("decodes C");
        assert_eq!(cache.bytes(), 200);

        // Oversized entry (300 > 200) is returned without evicting A or C.
        let big = cache
            .get_or_insert_luma(Some(k_big), &sink, |_| Some(luma(15, 20, 4)))
            .expect("decodes oversized");
        assert_eq!(big.width, 15);
        assert_eq!(cache.bytes(), 200);

        // A and C remain cached (zero-copy hits); B must decode again.
        let mut misses = 0_usize;
        let a2 = cache
            .get_or_insert_luma(Some(k_a), &sink, |_| {
                misses += 1;
                Some(luma(10, 10, 0))
            })
            .expect("A stays cached");
        let c2 = cache
            .get_or_insert_luma(Some(k_c), &sink, |_| {
                misses += 1;
                Some(luma(10, 10, 0))
            })
            .expect("C stays cached");
        assert_eq!(misses, 0);
        assert!(Arc::ptr_eq(&a, &a2));
        assert!(Arc::ptr_eq(&c, &c2));

        let _b2 = cache
            .get_or_insert_luma(Some(k_b), &sink, |_| {
                misses += 1;
                Some(luma(10, 10, 2))
            })
            .expect("B re-decodes after eviction");
        assert_eq!(misses, 1);
    }

    #[test]
    fn zero_copy_arc_hit_for_raster_and_alpha() {
        let shared = SharedDecodeCache::new(4096);
        let cache = &shared.images;
        let sink = noop_sink();
        let k = key(10, false);

        let (img1, alpha1) = cache
            .get_or_insert_raster(Some(k), &sink, |_| {
                Some((rgb_image(8, 8, 77), Some(luma(8, 8, 200))))
            })
            .expect("decodes raster");

        let mut called = false;
        let (img2, alpha2) = cache
            .get_or_insert_raster(Some(k), &sink, |_| {
                called = true;
                None
            })
            .expect("hits raster");

        assert!(!called);
        assert_eq!(cache.decodes(), 1);
        assert!(Arc::ptr_eq(&img1, &img2));
        assert!(Arc::ptr_eq(
            alpha1.as_ref().expect("alpha1"),
            alpha2.as_ref().expect("alpha2")
        ));
    }

    #[test]
    fn cyclic_reentrancy_does_not_deadlock() {
        let shared = SharedDecodeCache::new(4096);
        let cache = &shared.images;
        let sink = noop_sink();
        let k = key(42, true);

        let result = cache
            .get_or_insert_luma(Some(k), &sink, |inner_sink| {
                // Re-enter the exact same key on the same thread (simulating a cyclic /SMask).
                let nested = cache.get_or_insert_luma(Some(k), inner_sink, |_| {
                    Some(luma(4, 4, 123))
                })?;
                Some(nested)
            })
            .expect("completes without self-deadlock");

        assert_eq!(result.data, vec![123; 16]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn single_flight_deduplicates_concurrent_decodes() {
        let shared = SharedDecodeCache::new(4096);
        let k = key(99, true);
        let runs = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();

        let t1 = {
            let cache = shared.images.clone();
            let runs = Arc::clone(&runs);
            std::thread::spawn(move || {
                let sink = noop_sink();
                cache.get_or_insert_luma(Some(k), &sink, |_| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    while cache.in_flight_waiters(&k) == 0 {
                        std::thread::yield_now();
                    }
                    Some(luma(8, 8, 55))
                })
            })
        };

        started_rx.recv().expect("worker 1 started decoding");
        let sink = noop_sink();
        let from_t2 = shared
            .images
            .get_or_insert_luma(Some(k), &sink, |_| {
                runs.fetch_add(1, Ordering::SeqCst);
                Some(luma(8, 8, 66))
            })
            .expect("worker 2 receives deduplicated result");
        let from_t1 = t1
            .join()
            .expect("worker 1 finishes")
            .expect("worker 1 decoded");

        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&from_t1, &from_t2));
    }

    #[test]
    fn decoded_content_cache_enforces_byte_cap_and_entry_limit() {
        let content = DecodedContentCache::new(16);
        let s1 = content
            .get_or_insert_with(1, 16, || Some(Arc::from([1_u8; 8].as_slice())))
            .expect("inserts 1");
        let _s2 = content
            .get_or_insert_with(2, 16, || Some(Arc::from([2_u8; 8].as_slice())))
            .expect("inserts 2");
        assert_eq!(content.bytes(), 16);

        // Touch 1 so 2 is evicted when 3 arrives.
        let s1_hit = content
            .get_or_insert_with(1, 16, || panic!("1 should hit"))
            .expect("hits 1");
        assert!(Arc::ptr_eq(&s1, &s1_hit));

        let s3 = content
            .get_or_insert_with(3, 16, || Some(Arc::from([3_u8; 8].as_slice())))
            .expect("inserts 3");
        assert_eq!(content.bytes(), 16);

        // Oversized entry (> budget) is returned without evicting 1 or 3.
        let big = content
            .get_or_insert_with(4, 64, || Some(Arc::from([4_u8; 24].as_slice())))
            .expect("returns oversized");
        assert_eq!(big.len(), 24);
        assert_eq!(content.bytes(), 16);

        // 1 and 3 stay cached; 2 was evicted.
        assert!(Arc::ptr_eq(
            &s1,
            &content
                .get_or_insert_with(1, 16, || panic!("1 stays cached"))
                .expect("1")
        ));
        assert!(Arc::ptr_eq(
            &s3,
            &content
                .get_or_insert_with(3, 16, || panic!("3 stays cached"))
                .expect("3")
        ));
        let mut reloaded_2 = false;
        let _ = content.get_or_insert_with(2, 16, || {
            reloaded_2 = true;
            Some(Arc::from([2_u8; 8].as_slice()))
        });
        assert!(reloaded_2);

        // Public SharedDecodeCache API enforces `max_entry_bytes` per call.
        let shared = SharedDecodeCache::default();
        let mut calls = 0_usize;
        let _ = shared.get_or_insert_content(77, 4, || {
            calls += 1;
            Some(Arc::from([9_u8; 8].as_slice()))
        });
        let _ = shared.get_or_insert_content(77, 4, || {
            calls += 1;
            Some(Arc::from([9_u8; 8].as_slice()))
        });
        assert_eq!(calls, 2, "entries over max_entry_bytes are not cached");

        let cached = shared
            .get_or_insert_content(78, 8, || {
                calls += 1;
                Some(Arc::from([8_u8; 8].as_slice()))
            })
            .expect("caches within limit");
        let cached_hit = shared
            .get_or_insert_content(78, 8, || {
                calls += 1;
                Some(Arc::from([0_u8; 8].as_slice()))
            })
            .expect("hits within limit");
        assert_eq!(calls, 3);
        assert!(Arc::ptr_eq(&cached, &cached_hit));
    }

    #[test]
    fn shared_decode_cache_extension_slot_initializes_once_and_shares_across_clones() {
        struct ExtA(usize);
        struct ExtB(&'static str);

        let shared = SharedDecodeCache::default();
        let cloned = shared.clone();
        let mut inits = 0_usize;

        let a1 = shared.get_or_init_ext(|| {
            inits += 1;
            ExtA(42)
        });
        let a2 = cloned.get_or_init_ext(|| {
            inits += 1;
            ExtA(99)
        });
        let b1 = cloned.get_or_init_ext(|| ExtB("hello"));
        let b2 = shared.get_or_init_ext(|| ExtB("other"));

        assert_eq!(inits, 1);
        assert_eq!(a1.0, 42);
        assert!(Arc::ptr_eq(&a1, &a2));
        assert_eq!(b1.0, "hello");
        assert!(Arc::ptr_eq(&b1, &b2));
    }
}
