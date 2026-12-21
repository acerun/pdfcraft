use super::xref::XrefEntry;
use super::{Arc, BTreeMap, CosError, Dict, Document, HashMap, ObjRef, Object, Weak};

thread_local! {
    /// The objects being loaded on this thread, innermost last (see `Document::try_get`).
    static LOADING: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Indirect `/Length` values resolved during the current outermost load: a damaged file
    /// retries a parse several ways, and each retry would resolve the same lengths again
    /// (exponential in the chain of streams whose lengths point at further streams). Each is
    /// kept with whether resolving it read unsaved edits.
    pub(super) static LENGTHS: std::cell::RefCell<HashMap<ObjRef, Length>> = std::cell::RefCell::new(HashMap::new());
    /// What the loads running on this thread have read ([`ReadFrame`]): the open frames'
    /// start offsets and max decoded object-stream sizes, the object numbers read inside them,
    /// and how often that list was full.
    static READS: std::cell::RefCell<ReadsState> = const { std::cell::RefCell::new(ReadsState::new()) };
    /// Unsaved edits read on this thread (`Document::try_get`, and a `/Length` in `Document::load`).
    static OVERLAY_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How deep `Document::scan_for` is nested on this thread, and how many indirect `/Length`
    /// values the outermost scan and those inside it have resolved ([`ScanLengths`]).
    static SCAN_LENGTHS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// The indirect `/Length` values a scan of the file for an object may resolve, shared with the
/// scans it leads to. Each header in the file that starts with the object's number is parsed, and
/// a `/Length` that names an object the cross-reference table cannot place scans the file for that
/// one: a damaged file with many such headers, each naming another missing object, would read the
/// whole file once per header. Past the budget a `/Length` is left unresolved, and the stream is
/// read as before resolution, by its `endstream`.
pub(super) struct ScanLengths;

impl ScanLengths {
    /// A real object is defined once per revision, and its `/Length` once per definition.
    pub(super) const MAX: u32 = 32;

    /// Marks a scan as running; the outermost one starts the budget afresh.
    pub(super) fn enter() -> Self {
        SCAN_LENGTHS.with(|c| {
            let (depth, used) = c.get();
            c.set((depth.saturating_add(1), if depth == 0 { 0 } else { used }));
        });
        ScanLengths
    }

    /// Whether one more `/Length` may be resolved, counting it if so.
    pub(super) fn take(&self) -> bool {
        SCAN_LENGTHS.with(|c| {
            let (depth, used) = c.get();
            if used >= Self::MAX {
                return false;
            }
            c.set((depth, used.saturating_add(1)));
            true
        })
    }
}

impl Drop for ScanLengths {
    fn drop(&mut self) {
        SCAN_LENGTHS.with(|c| {
            let (depth, used) = c.get();
            c.set((depth.saturating_sub(1), used));
        });
    }
}

/// A resolved `/Length` in [`LENGTHS`]: its value, whether resolving it read unsaved edits, and
/// what it read.
pub(super) type Length = (Option<i64>, bool, Reads);

struct ReadsState {
    /// Stack of `(held_start, max_objstm_bytes)` for each currently open [`ReadFrame`].
    frames: Vec<(usize, usize)>,
    held: Vec<u32>,
    full: u64,
}

impl ReadsState {
    const fn new() -> Self {
        Self { frames: Vec::new(), held: Vec::new(), full: 0 }
    }
}

/// The other objects a cached load read: an object stream for a member, an indirect `/Length`,
/// and what those read in turn, plus the largest decoded object stream size touched. Clones
/// share the caches, so a document whose edits include one of them (or a stream-limited view
/// tighter than `max_objstm_bytes`) reads the object again instead (`Document::try_get`);
/// `nums: None` is a load that read more than [`Reads::MAX`], which an edited document always
/// reads again.
#[derive(Clone, Debug, Default)]
pub(super) struct Reads {
    nums: Option<Arc<[u32]>>,
    max_objstm_bytes: usize,
}

impl Reads {
    /// Objects one entry keeps: a member's stream and a length or two, and what they read.
    const MAX: usize = 64;
    /// Object numbers the open frames keep between them.
    const HELD: usize = 4096;

    /// Whether `overlay` (a document's edits) holds any of these objects.
    pub(super) fn touch(&self, overlay: &BTreeMap<u32, Slot>) -> bool {
        !overlay.is_empty() && self.nums.as_ref().is_none_or(|nums| nums.iter().any(|n| overlay.contains_key(n)))
    }

    pub(super) fn max_objstm_bytes(&self) -> usize {
        self.max_objstm_bytes
    }

    fn bytes(&self) -> usize {
        self.nums.as_ref().map_or(0, |nums| nums.len().saturating_mul(std::mem::size_of::<u32>()))
    }
}

/// Record that the current open loads depended on an object stream whose decoded size is `len`.
pub(super) fn note_objstm_bytes(len: usize) {
    if len == 0 {
        return;
    }
    READS.with(|r| {
        let mut state = r.borrow_mut();
        for (_, max_len) in &mut state.frames {
            *max_len = (*max_len).max(len);
        }
    });
}

/// Counts `num` as read by the loads open on this thread, with what loading it read (`reads`).
pub(super) fn note_read(num: u32, reads: Option<&Reads>) {
    READS.with(|r| {
        let state = &mut *r.borrow_mut();
        if state.frames.is_empty() {
            return;
        }
        if let Some(sub) = reads
            && sub.max_objstm_bytes > 0
        {
            for (_, max_len) in &mut state.frames {
                *max_len = (*max_len).max(sub.max_objstm_bytes);
            }
        }
        let more = reads.map_or(Some(&[][..]), |r| r.nums.as_deref());
        match more {
            Some(more) if state.held.len().saturating_add(more.len()) < Reads::HELD => {
                state.held.push(num);
                state.held.extend_from_slice(more);
            }
            _ => state.full = state.full.wrapping_add(1),
        }
    });
}

/// Collects what one load reads, for [`Reads`]; frames nest, and each read counts for every
/// frame open around it.
pub(super) struct ReadFrame {
    start: usize,
    full: u64,
}

impl ReadFrame {
    pub(super) fn enter() -> Self {
        READS.with(|r| {
            let state = &mut *r.borrow_mut();
            let start = state.held.len();
            state.frames.push((start, 0));
            ReadFrame { start, full: state.full }
        })
    }

    /// What was read since the frame opened.
    pub(super) fn reads(&self) -> Reads {
        READS.with(|r| {
            let state = &*r.borrow();
            let max_objstm_bytes = state.frames.last().map_or(0, |&(_, max_len)| max_len);
            if state.full != self.full {
                return Reads { nums: None, max_objstm_bytes };
            }
            let mut nums = state.held.get(self.start..).unwrap_or_default().to_vec();
            nums.sort_unstable();
            nums.dedup();
            Reads { nums: (nums.len() <= Reads::MAX).then(|| Arc::from(nums)), max_objstm_bytes }
        })
    }
}

impl Drop for ReadFrame {
    fn drop(&mut self) {
        READS.with(|r| {
            let state = &mut *r.borrow_mut();
            state.frames.pop();
            if state.frames.is_empty() {
                state.held.clear();
            }
        });
    }
}

/// Unsaved edits read so far on this thread: a load during which this changes depended on one.
pub(super) fn overlay_reads() -> u64 {
    OVERLAY_READS.with(std::cell::Cell::get)
}

pub(super) fn note_overlay_read() {
    OVERLAY_READS.with(|c| c.set(c.get().wrapping_add(1)));
}

/// Marks an object as being loaded on this thread. Loading can re-enter (indirect stream
/// `/Length`, object streams): an object already being loaded is a cycle, and the nesting is
/// bounded as well.
pub(super) struct LoadGuard;

impl LoadGuard {
    const MAX: usize = 32;

    pub(super) fn enter(num: u32) -> Option<Self> {
        LOADING.with(|l| {
            let mut l = l.borrow_mut();
            if l.len() >= Self::MAX || l.contains(&num) {
                return None;
            }
            l.push(num);
            Some(LoadGuard)
        })
    }
}

/// Whether an object is being loaded on this thread: [`LENGTHS`] holds only while one is, since
/// it is cleared when the outermost load ends.
pub(super) fn loading() -> bool {
    LOADING.with(|l| !l.borrow().is_empty())
}

/// What loading a file object gave, kept in the document's cache either way.
pub(super) type Loaded = Result<Arc<Object>, CosError>;

/// The bytes a load result holds of its own ([`held_bytes`]); a failure holds none.
pub(super) fn loaded_bytes(loaded: &Loaded, data: &Arc<Vec<u8>>) -> usize {
    loaded.as_ref().map_or(0, |o| held_bytes(o, data, 0))
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        let outermost = LOADING.with(|l| {
            let mut l = l.borrow_mut();
            l.pop();
            l.is_empty()
        });
        if outermost {
            LENGTHS.with(|m| m.borrow_mut().clear());
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ObjStm {
    /// One slot per member in stream order, since cross-reference entries name a member by its
    /// position: (object number, byte offset within `data`), or `None` for a member whose number
    /// or offset is unusable ([`objstm_member`]).
    pub(super) index: Vec<Option<(u32, usize)>>,
    pub(super) data: Arc<Vec<u8>>,
    /// What parsing it read: the stream itself and its `/Length`, `/DecodeParms` and so on.
    pub(super) reads: Reads,
}

/// Where member `num` of an object stream starts: its `offset` past `/First` (`first`), when the
/// number is an object number and the start lies inside the decoded `len` bytes. Checked on every
/// target, so a 32-bit build neither truncates nor wraps a large `/First` or offset (#1815).
pub(super) fn objstm_member(num: i64, offset: i64, first: Option<usize>, len: usize) -> Option<(u32, usize)> {
    let num = u32::try_from(num).ok()?;
    let start = first?.checked_add(usize::try_from(offset).ok()?)?;
    (start < len).then_some((num, start))
}

/// What reading single objects found, shared by clones and reset with the object cache: the objects
/// that could not be read (`Document::unreadable_objects`) and those read with a repair
/// (`Document::repaired_objects`).
#[derive(Debug, Default)]
pub(super) struct ObjectNotes {
    pub(super) unreadable: Noted,
    pub(super) repaired: Noted,
}

/// Objects, each with a reason. Bounded: a document records past [`Noted::MAX`] of the objects it
/// shows only the fact that there were more. Entries a clone has edited are hidden from it and do
/// not count, so the whole list holds at most `MAX` plus the objects edited in clones.
#[derive(Debug, Default)]
pub(super) struct Noted {
    pub(super) objects: BTreeMap<u32, (u16, String)>,
    pub(super) more: bool,
}

impl Noted {
    pub(super) const MAX: usize = 100;
    /// Characters of a reason kept: a parser's message can quote the bytes it stopped at.
    const REASON: usize = 160;

    /// Whether `num` is to be recorded: not listed yet and there is room among the entries the
    /// asking document still shows (`hidden` are the ones it has edited, as in [`Self::lines`]),
    /// so a clone's edits never use up its own allowance. A full list notes that there were more,
    /// so a caller asks this before building the reason.
    pub(super) fn wants(&mut self, num: u32, hidden: impl Fn(u32) -> bool) -> bool {
        if self.objects.contains_key(&num) {
            return false;
        }
        if self.objects.keys().filter(|n| !hidden(**n)).count() >= Self::MAX {
            self.more = true;
            return false;
        }
        true
    }

    /// Record `num` once; the first reason given is kept.
    pub(super) fn note(&mut self, num: u32, generation: u16, reason: &str, hidden: impl Fn(u32) -> bool) {
        if self.wants(num, hidden) {
            self.objects.insert(num, (generation, reason.chars().take(Self::REASON).collect()));
        }
    }

    /// One line per recorded object not `hidden`, saying what happened to it (`what`, as "could
    /// not be read"), then one saying there were more, if there were.
    pub(super) fn lines(&self, hidden: impl Fn(u32) -> bool, what: &str) -> Vec<String> {
        // Clones share the list and each hides its own edits, so the list may hold more than
        // `MAX` entries in all; each document still shows at most `MAX`.
        let mut shown = self.objects.iter().filter(|(num, _)| !hidden(**num));
        let mut lines: Vec<String> =
            shown.by_ref().take(Self::MAX).map(|(num, (generation, reason))| format!("object {num} {generation} {what}: {reason}")).collect();
        if self.more || shown.next().is_some() {
            lines.push(format!("more objects {what}; only the first {} are listed", Self::MAX));
        }
        lines
    }
}

/// Where an overlay slot came from.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Slot {
    Set(u16, Arc<Object>),
    /// Both generations accepted from a damaged live source slot survive a repair-aware edit.
    /// A full rewrite is required: a new xref slot cannot encode two generations.
    RepairedSet(u16, u16, Arc<Object>),
    Freed(u16),
}

/// An immutable input/decode context shared by document clones. Holding this identity
/// retains neither the input bytes nor the parsed document. Weak ownership prevents an
/// expired identity from matching a later allocation at the same address.
#[derive(Clone, Debug)]
pub struct SourceIdentity(pub(super) Weak<()>);

impl PartialEq for SourceIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for SourceIdentity {}

/// What a document reads as: its source ([`SourceIdentity`]), its trailer and every object changed
/// since it was opened. A clone, or a snapshot that undo restores, has the same state, and every
/// change makes a different one. Changed objects are compared as allocations, which the state
/// keeps alive, so a later object can't take an address one of them had.
#[derive(Clone)]
pub struct ReadState {
    pub(super) source: SourceIdentity,
    pub(super) trailer: Dict,
    pub(super) overlay: BTreeMap<u32, Slot>,
}

impl ReadState {
    /// Whether `doc` reads as this state.
    pub fn matches(&self, doc: &Document) -> bool {
        self.source == doc.source_identity()
            && self.trailer == doc.trailer
            && self.overlay.len() == doc.overlay.len()
            && self.overlay.iter().zip(&doc.overlay).all(|((a, x), (b, y))| {
                a == b
                    && match (x, y) {
                        (Slot::Set(g, o), Slot::Set(h, p)) => g == h && Arc::ptr_eq(o, p),
                        (Slot::RepairedSet(g, a, o), Slot::RepairedSet(h, b, p)) => g == h && a == b && Arc::ptr_eq(o, p),
                        (Slot::Freed(g), Slot::Freed(h)) => g == h,
                        _ => false,
                    }
            })
    }
}

impl std::fmt::Debug for ReadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadState").field("changed_objects", &self.overlay.len()).finish_non_exhaustive()
    }
}

/// A temporary reader for whole-document work. Its caches never populate the editor or
/// undo snapshots. Returned objects survive cache eviction; a stream read from the file is a
/// view into the input bytes (it keeps the whole input alive while held, not a copy).
pub(crate) struct ObjectReader {
    pub(crate) document: Document,
}

impl ObjectReader {
    pub(super) const OBJECTS: usize = 128;
    pub(super) const STREAM_BYTES: usize = 8 * 1024 * 1024;

    pub(crate) fn get(&mut self, reference: ObjRef) -> Arc<Object> {
        self.try_get(reference).unwrap_or_else(|_| Arc::new(Object::Null))
    }

    pub(crate) fn try_get(&mut self, reference: ObjRef) -> Result<Arc<Object>, CosError> {
        let object = self.document.try_get_reference(reference);
        // A missed eviction here only costs a re-parse, so never fail the read on a poisoned
        // lock. The editing-cache evictors propagate instead; they guard user edits.
        if let Ok(mut streams) = self.document.objstms.lock()
            && (streams.owned() > Self::STREAM_BYTES || streams.len() >= Self::OBJECTS)
        {
            // Retain one oversized active stream so its next object does not require
            // decoding it again. That stream still obeys the document's decode cap.
            let current = match self.document.xref_entry(reference.num) {
                Some(XrefEntry::InStream { stream, .. }) => Some(stream),
                _ => None,
            };
            streams.evict_to_budget(Self::OBJECTS - 1, Self::STREAM_BYTES, current);
        }
        // Parsed objects stay cached (an indirect /Length or a dictionary read again costs a
        // lookup, not a parse) until the cache passes its object count or holds more than
        // STREAM_BYTES of data of its own. Streams read from the file are views into the
        // input bytes, which the document keeps anyway, so they don't count; decrypted
        // streams and strings do. Checked after failed loads too: resolving a /Length may
        // have cached large objects.
        if let Ok(mut cache) = self.document.cache.lock()
            && (cache.len() >= Self::OBJECTS || cache.owned() > Self::STREAM_BYTES)
        {
            cache.clear();
        }
        object
    }
}

#[cfg(test)]
thread_local! {
    /// Cross-reference sections read on this thread.
    pub(super) static SECTION_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct LruNode<V> {
    key: u32,
    val: V,
    cost: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Zero-`unsafe` O(1) slab doubly-linked LRU cache keyed by PDF object number (`u32`).
///
/// Tracks entry count (`len`) and total owned byte cost (`bytes`) incrementally so reads,
/// insertions, promotions, and tail evictions are all O(1) without ever flushing the whole cache.
pub(crate) struct SlabLru<V> {
    index: HashMap<u32, usize>,
    nodes: Vec<Option<LruNode<V>>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    bytes: u128,
    len: usize,
}

impl<V> Default for SlabLru<V> {
    fn default() -> Self {
        Self { index: HashMap::new(), nodes: Vec::new(), free: Vec::new(), head: None, tail: None, bytes: 0, len: 0 }
    }
}

impl<V> SlabLru<V> {
    fn unlink(&mut self, slot: usize) {
        let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) else {
            return;
        };
        let prev = node.prev.take();
        let next = node.next.take();
        match prev {
            Some(p) => {
                if let Some(prev_node) = self.nodes.get_mut(p).and_then(Option::as_mut) {
                    prev_node.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(next_node) = self.nodes.get_mut(n).and_then(Option::as_mut) {
                    next_node.prev = prev;
                }
            }
            None => self.tail = prev,
        }
    }

    fn push_front(&mut self, slot: usize) {
        let old_head = self.head;
        let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) else {
            return;
        };
        node.prev = None;
        node.next = old_head;
        match old_head {
            Some(h) => {
                if let Some(head_node) = self.nodes.get_mut(h).and_then(Option::as_mut) {
                    head_node.prev = Some(slot);
                }
            }
            None => self.tail = Some(slot),
        }
        self.head = Some(slot);
    }

    fn move_to_front(&mut self, slot: usize) {
        if self.head == Some(slot) {
            return;
        }
        self.unlink(slot);
        self.push_front(slot);
    }

    fn remove_slot(&mut self, slot: usize) -> bool {
        self.unlink(slot);
        let Some(node) = self.nodes.get_mut(slot).and_then(Option::take) else {
            return false;
        };
        self.index.remove(&node.key);
        self.bytes = self.bytes.saturating_sub(node.cost as u128);
        self.len = self.len.saturating_sub(1);
        self.free.push(slot);
        true
    }

    pub(super) fn get(&mut self, key: &u32) -> Option<&V> {
        let slot = *self.index.get(key)?;
        self.move_to_front(slot);
        self.nodes.get(slot).and_then(Option::as_ref).map(|node| &node.val)
    }

    pub(super) fn insert(&mut self, key: u32, val: V, cost: usize) {
        if let Some(&slot) = self.index.get(&key) {
            if let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) {
                self.bytes = self.bytes.saturating_sub(node.cost as u128).saturating_add(cost as u128);
                node.val = val;
                node.cost = cost;
            }
            self.move_to_front(slot);
            return;
        }
        let node = LruNode { key, val, cost, prev: None, next: None };
        let slot = if let Some(slot) = self.free.pop() {
            if let Some(entry) = self.nodes.get_mut(slot) {
                *entry = Some(node);
            }
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };
        self.index.insert(key, slot);
        self.push_front(slot);
        self.bytes = self.bytes.saturating_add(cost as u128);
        self.len = self.len.saturating_add(1);
    }

    /// Evict least-recently-used entries from the tail until `len <= max_entries` and
    /// `owned() <= max_bytes`. If `keep` is specified, never evict `keep` when it is the sole
    /// remaining entry (e.g. a single oversized newcomer).
    pub(crate) fn evict_to_budget(&mut self, max_entries: usize, max_bytes: usize, keep: Option<u32>) {
        let max_bytes = max_bytes as u128;
        while self.len > max_entries || self.bytes > max_bytes {
            let Some(mut victim) = self.tail else { break };
            if let Some(keep_key) = keep
                && self.nodes.get(victim).and_then(Option::as_ref).is_some_and(|node| node.key == keep_key)
            {
                let Some(prev) = self.nodes.get(victim).and_then(Option::as_ref).and_then(|node| node.prev) else {
                    break;
                };
                victim = prev;
            }
            if !self.remove_slot(victim) {
                break;
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: &u32) -> bool {
        self.index.contains_key(key)
    }

    pub(crate) fn owned(&self) -> usize {
        usize::try_from(self.bytes).unwrap_or(usize::MAX)
    }

    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
        self.len = 0;
    }

    #[cfg(test)]
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&u32) -> bool) {
        let mut cursor = self.head;
        while let Some(slot) = cursor {
            let Some(node) = self.nodes.get(slot).and_then(Option::as_ref) else {
                break;
            };
            let (key, next) = (node.key, node.next);
            if !keep(&key) {
                self.remove_slot(slot);
            }
            cursor = next;
        }
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.nodes.iter().filter_map(|slot| slot.as_ref().map(|node| &node.val))
    }
}

/// What loading each object gave (a failure as well), by number, each with what it holds ([`held_bytes`]) measured once, when it goes
/// in, and their sum kept beside them in an O(1) LRU cache.
///
/// Both caches are bounded by those bytes. Summing them on every read walked every cached object
/// whole each time: a file whose page dictionaries carry kilobytes of private data (InDesign's
/// `/PieceInfo`) took seconds to open, almost all of it re-measuring objects already measured
/// (#5873).
#[derive(Default)]
pub(crate) struct ObjectCache {
    lru: SlabLru<(Loaded, Reads)>,
}

impl ObjectCache {
    /// What loading `num` gave, and what that load read (promotes `num` to most-recently-used).
    pub(super) fn get(&mut self, num: &u32) -> Option<(&Loaded, &Reads)> {
        self.lru.get(num).map(|(object, reads)| (object, reads))
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, num: &u32) -> bool {
        self.lru.contains_key(num)
    }

    /// Keep what loading `num` gave, which holds `owned` bytes ([`loaded_bytes`]), and what it read.
    pub(super) fn insert(&mut self, num: u32, object: Loaded, owned: usize, reads: Reads) {
        let cost = owned.saturating_add(reads.bytes());
        self.lru.insert(num, (object, reads), cost);
    }

    pub(crate) fn evict_to_budget(&mut self, max_entries: usize, max_bytes: usize, keep: Option<u32>) {
        self.lru.evict_to_budget(max_entries, max_bytes, keep);
    }

    pub(crate) fn len(&self) -> usize {
        self.lru.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lru.is_empty()
    }

    /// The bytes the cached objects hold between them.
    pub(crate) fn owned(&self) -> usize {
        self.lru.owned()
    }

    pub(crate) fn clear(&mut self) {
        self.lru.clear();
    }

    #[cfg(test)]
    pub(crate) fn retain(&mut self, keep: impl FnMut(&u32) -> bool) {
        self.lru.retain(keep);
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &Arc<Object>> {
        self.lru.values().filter_map(|(object, _)| object.as_ref().ok())
    }
}

/// Owned memory cost of a decoded [`ObjStm`] (stream bytes + member index + dependency list).
pub(super) fn objstm_bytes(stream: &ObjStm) -> usize {
    stream
        .data
        .capacity()
        .saturating_add(stream.index.capacity().saturating_mul(std::mem::size_of::<Option<(u32, usize)>>()))
        .saturating_add(stream.reads.bytes())
}

/// Bounded O(1) LRU cache of decoded object streams (`/Type /ObjStm`).
#[derive(Default)]
pub(crate) struct ObjStmCache {
    lru: SlabLru<Arc<ObjStm>>,
}

impl ObjStmCache {
    pub(super) fn get(&mut self, num: &u32) -> Option<&Arc<ObjStm>> {
        self.lru.get(num)
    }

    pub(super) fn insert(&mut self, num: u32, stream: Arc<ObjStm>) {
        let cost = objstm_bytes(&stream);
        self.lru.insert(num, stream, cost);
    }

    pub(crate) fn evict_to_budget(&mut self, max_entries: usize, max_bytes: usize, keep: Option<u32>) {
        self.lru.evict_to_budget(max_entries, max_bytes, keep);
    }

    pub(crate) fn len(&self) -> usize {
        self.lru.len()
    }

    pub(crate) fn owned(&self) -> usize {
        self.lru.owned()
    }

    pub(crate) fn clear(&mut self) {
        self.lru.clear();
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lru.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, num: &u32) -> bool {
        self.lru.contains_key(num)
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &Arc<ObjStm>> {
        self.lru.values()
    }
}

/// Nesting [`held_bytes`] walks: past the parser's own nesting limit, so every parsed object
/// is measured in full.
const OWNED_BYTES_DEPTH: usize = 256;

/// What keeping `object` parsed costs: string and stream data that is not a view into `data`
/// (the input file), and the parsed tree around it -- an [`Object`] per value and a key per
/// dictionary entry. An object nested deeper than [`OWNED_BYTES_DEPTH`] cannot be measured and
/// counts as too large to keep.
///
/// The tree counts. Measured by its strings and streams alone, a page dictionary carrying
/// InDesign's `/PieceInfo` -- thousands of small numeric arrays, parsed into tens of thousands of
/// values -- weighed nothing, so the caches kept a thousand of them: a 35 MB file held 1.5 GB
/// (#5873).
pub(crate) fn held_bytes(object: &Object, data: &Arc<Vec<u8>>, depth: usize) -> usize {
    if depth > OWNED_BYTES_DEPTH {
        return usize::MAX;
    }
    let node = std::mem::size_of::<Object>();
    // A key, its slot beside the value, and room in the index a large dictionary keeps.
    let entry = |key: &[u8]| key.len().saturating_add(std::mem::size_of::<(crate::cos::Name, Object)>()).saturating_add(16);
    let dict = |d: &crate::cos::Dict, start: usize| {
        d.iter().fold(start, |n, (k, v)| n.saturating_add(entry(k)).saturating_add(held_bytes(v, data, depth + 1)))
    };
    match object {
        Object::String(s) => node.saturating_add(s.bytes.len()),
        Object::Name(n) => node.saturating_add(n.len()),
        Object::Stream(s) => dict(&s.dict, node.saturating_add(if s.raw.shares(data) { 0 } else { s.raw.len() })),
        Object::Array(a) => a.iter().fold(node, |n, v| n.saturating_add(held_bytes(v, data, depth + 1))),
        Object::Dict(d) => dict(d, node),
        _ => node,
    }
}

/// How an encrypted document is opened: with a password, or with the file key of a document
/// that has the same encryption (an earlier revision of the same file).
pub(super) enum Credentials<'a> {
    Password(Option<&'a str>),
    Handler { handler: &'a Arc<crate::crypt::SecurityHandler>, id0: Vec<u8> },
}
