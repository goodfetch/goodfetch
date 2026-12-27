//! The entries memory holds (#2169), each in a slot of its own: the text
//! of the crawl request it was visited for and its identity's, in one
//! allocation, its space, its state, and the place it holds in the queue
//! its state names. Each space's table and each queue keeps slot numbers,
//! a table finding an identity by its hash, so an entry costs its text,
//! its slot, a bucket of a few bytes and a place in a queue, about 95
//! bytes for a URL of 46 at the default budget.
//!
//! A place in a queue stands while its slot's state names that queue and
//! the slot holds the place's position, of which it keeps the low 32
//! bits: a queue never holds 2^32 places at once, so a place a later one
//! left behind, or one whose slot was freed and used again, never stands.
//! A slot freed while a writer job runs is used again once the next job
//! begins, so the job's journal never names another entry's slot.
//!
//! Size: one concern, the slab, prefix table, hash tables, run-length encoded
//! written queue and undo-journal entries backing `UnwrittenVisits` in memory.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher as _};

use goodfetch_engine::entropy::Entropy;
use hashbrown::HashTable;
use siphasher::sip::SipHasher13;

use super::Space;
use super::budget::hash_table_bytes;

/// A slot's number.
pub(super) type Id = u32;

/// No slot: the end of the free list, or a journal's change of an entry
/// that left memory.
pub(super) const NONE: Id = Id::MAX;

/// The slots a chunk of the slab holds once it is full. A chunk never
/// moves, so the slab grows with no copy of what it holds; only the first
/// grows by doubling, so a few entries take a few slots.
const CHUNK: usize = 1024;

/// What a slot holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    /// No entry; `at` is the next free slot.
    Free,
    /// A chain's end held until its visit job runs, in no queue.
    Pending,
    /// An entry in no queue yet, for as long as one lock is held.
    Unplaced,
    /// An entry in the written queue.
    Written,
    /// An entry in the resident queue.
    Resident,
    /// An entry moved as memory gave back room; `at` is its new slot.
    Moved,
}

/// Maximum distinct `method + scheme://authority/` prefixes interned at once
/// for [`Space::Visited`] entries (`0` is reserved for inline storage, #3488).
const MAX_PREFIXES: usize = 64;

const SPACE_MASK: u8 = 0b11;
const STATE_SHIFT: u8 = 2;
const STATE_MASK: u8 = 0b111;

const fn pack_flags(space: Space, state: State) -> u8 {
    let space_bits = match space {
        Space::Visited => 0,
        Space::Learned => 1,
        Space::Seed => 2,
    };
    let state_bits = match state {
        State::Free => 0,
        State::Pending => 1,
        State::Unplaced => 2,
        State::Written => 3,
        State::Resident => 4,
        State::Moved => 5,
    };
    space_bits | (state_bits << STATE_SHIFT)
}

#[derive(Debug)]
struct Slot {
    /// The crawl request's text, then the identity's suffix (the full identity
    /// when `prefix == 0`).
    text: Box<str>,
    /// The low 32 bits of the position of its place in its queue, or the
    /// next free slot, or the slot it moved to.
    at: u32,
    /// The length of the crawl request's text.
    visitor: u16,
    /// Interned prefix index (`0` = inline, `1..=MAX_PREFIXES` = `prefixes[prefix - 1]`).
    prefix: u8,
    /// Packed [`Space`] (low 2 bits) and [`State`] (bits 2..5).
    flags: u8,
}

const _: () = assert!(size_of::<Slot>() == 2 * size_of::<usize>() + 8);

impl Slot {
    fn free(next: Id) -> Self {
        Self {
            text: Box::default(),
            at: next,
            visitor: 0,
            prefix: 0,
            flags: pack_flags(Space::Visited, State::Free),
        }
    }

    const fn space(&self) -> Space {
        match self.flags & SPACE_MASK {
            0 => Space::Visited,
            1 => Space::Learned,
            _ => Space::Seed,
        }
    }

    const fn state(&self) -> State {
        match (self.flags >> STATE_SHIFT) & STATE_MASK {
            0 => State::Free,
            1 => State::Pending,
            2 => State::Unplaced,
            3 => State::Written,
            4 => State::Resident,
            _ => State::Moved,
        }
    }

    const fn set_state(&mut self, state: State) {
        self.flags = pack_flags(self.space(), state);
    }

    fn suffix(&self) -> &str {
        &self.text[usize::from(self.visitor)..]
    }

    const fn live(&self) -> bool {
        !matches!(self.state(), State::Free | State::Moved)
    }
}

/// Splits a visited identity into `(prefix, suffix)` right after its
/// `scheme://authority/` slash when `suffix` is non-empty, so repeated origins
/// share one allocation across slots (#3488).
fn split_url_prefix(identity: &str) -> Option<(&str, &str)> {
    let scheme_end = identity.find("://")?;
    let after_scheme = scheme_end + 3;
    let slash = identity[after_scheme..].find('/')?;
    let split = after_scheme + slash + 1;
    let (prefix, suffix) = identity.split_at(split);
    (!suffix.is_empty()).then_some((prefix, suffix))
}

#[derive(Debug, Default)]
struct PrefixSlot {
    text: Box<str>,
    refs: u32,
}

/// Reference-counted table of up to [`MAX_PREFIXES`] active visited-URL origin
/// prefixes; entries release their text immediately when `refs` hits zero so
/// multi-domain crawls never leak dead origins (#3488).
#[derive(Debug, Default)]
struct PrefixTable {
    slots: Vec<PrefixSlot>,
    bytes: usize,
    last: u8,
}

impl PrefixTable {
    fn get(&self, prefix: u8) -> &str {
        if prefix == 0 {
            ""
        } else {
            &self.slots[usize::from(prefix - 1)].text
        }
    }

    fn intern(&mut self, prefix: &str) -> u8 {
        if self.last != 0
            && let Some(slot) = self.slots.get_mut(usize::from(self.last - 1))
            && slot.refs > 0
            && &*slot.text == prefix
        {
            let Some(next) = slot.refs.checked_add(1) else {
                return 0;
            };
            slot.refs = next;
            return self.last;
        }
        let mut free_index = None;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.refs == 0 {
                if free_index.is_none() {
                    free_index = Some(index);
                }
            } else if &*slot.text == prefix {
                let Some(next) = slot.refs.checked_add(1) else {
                    return 0;
                };
                slot.refs = next;
                let code =
                    u8::try_from(index + 1).expect("invariant: MAX_PREFIXES fits in a non-zero u8");
                self.last = code;
                return code;
            }
        }
        if let Some(index) = free_index {
            let slot = &mut self.slots[index];
            slot.text = Box::from(prefix);
            slot.refs = 1;
            self.bytes += prefix.len();
            let code =
                u8::try_from(index + 1).expect("invariant: MAX_PREFIXES fits in a non-zero u8");
            self.last = code;
            return code;
        }
        if self.slots.len() >= MAX_PREFIXES {
            return 0;
        }
        if self.slots.len() == self.slots.capacity() {
            let target = (self.slots.len() * 2).clamp(1, MAX_PREFIXES);
            self.slots.reserve_exact(target - self.slots.len());
        }
        self.slots.push(PrefixSlot {
            text: Box::from(prefix),
            refs: 1,
        });
        self.bytes += prefix.len();
        let code =
            u8::try_from(self.slots.len()).expect("invariant: MAX_PREFIXES fits in a non-zero u8");
        self.last = code;
        code
    }

    fn release(&mut self, prefix: u8) {
        if prefix == 0 {
            return;
        }
        let slot = &mut self.slots[usize::from(prefix - 1)];
        slot.refs -= 1;
        if slot.refs == 0 {
            self.bytes -= slot.text.len();
            slot.text = Box::default();
            if self.last == prefix {
                self.last = 0;
            }
        }
    }

    fn trimmed_len(&self) -> usize {
        self.slots
            .iter()
            .rposition(|slot| slot.refs > 0)
            .map_or(0, |last| last + 1)
    }

    fn shrink(&mut self) -> bool {
        let len = self.trimmed_len();
        if len == 0 {
            return true;
        }
        self.slots.truncate(len);
        self.slots.shrink_to_fit();
        false
    }

    fn container_bytes(&self) -> usize {
        size_of::<Self>() + self.slots.capacity() * size_of::<PrefixSlot>()
    }

    fn least_bytes(&self) -> usize {
        let len = self.trimmed_len();
        if len == 0 {
            0
        } else {
            size_of::<Self>() + len * size_of::<PrefixSlot>()
        }
    }
}

/// Run-length encoded entry in a writer job's undo journal (#3488):
/// contiguous newly inserted slots collapse into a single `AbsentRun`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JournalEntry {
    /// Contiguous newly-added (or previously pending) slots `start..start + len`.
    AbsentRun { start: Id, len: u32 },
    /// An entry that stood in a queue at `(state, at)` before the change.
    Placed { id: Id, state: State, at: u32 },
}

/// Appends `(id, before)` to `changes`, merging contiguous `Absent` runs.
pub(super) fn push_journal_entry(changes: &mut Vec<JournalEntry>, id: Id, before: Before) {
    match before {
        Before::Absent => {
            if let Some(JournalEntry::AbsentRun { start, len }) = changes.last_mut()
                && start.checked_add(*len) == Some(id)
                && let Some(next_len) = len.checked_add(1)
            {
                *len = next_len;
            } else {
                changes.push(JournalEntry::AbsentRun { start: id, len: 1 });
            }
        }
        Before::Placed(state, at) => {
            changes.push(JournalEntry::Placed { id, state, at });
        }
    }
}

/// What a writer job's change found of an entry, which its failure puts
/// back.
#[derive(Clone, Copy, Debug)]
pub(super) enum Before {
    /// The job added it, or it was a chain's pending end: it leaves.
    Absent,
    /// It held a place in the queue the state names, at that position.
    Placed(State, u32),
}

/// Keyed SipHash-1-3 hasher seeded from [`Entropy`] (ADR 0059, #4481):
/// OS-random keys in production crawls preserve `HashDoS` resistance on
/// untrusted crawled URLs, while [`Entropy::seeded`] makes `SwissTable`
/// placement deterministic in benchmarks and simulation tests.
#[derive(Clone, Copy, Debug)]
struct KeyedSipHash13 {
    k0: u64,
    k1: u64,
}

const _: () = assert!(size_of::<KeyedSipHash13>() == 16);

impl KeyedSipHash13 {
    fn from_entropy(entropy: &mut Entropy) -> Self {
        Self {
            k0: entropy.next_u64(),
            k1: entropy.next_u64(),
        }
    }
}

impl BuildHasher for KeyedSipHash13 {
    type Hasher = SipHasher13;

    fn build_hasher(&self) -> Self::Hasher {
        SipHasher13::new_with_keys(self.k0, self.k1)
    }
}

/// The slots, in chunks.
#[derive(Debug)]
struct Slab {
    chunks: Vec<Vec<Slot>>,
    /// The slots made so far (`< 2^32`).
    used: u32,
    /// The first free slot, or [`NONE`].
    free: Id,
    /// The slots holding an entry (`<= used`).
    live: u32,
    /// The slots freed since the running writer job began.
    freed: Vec<Id>,
    /// The bytes the entries' slot texts allocate (excluding interned prefixes).
    texts: usize,
    /// Lazily allocated origin-prefix table for [`Space::Visited`] slots.
    prefixes: Option<Box<PrefixTable>>,
    hasher: KeyedSipHash13,
}

impl Slab {
    fn used(&self) -> usize {
        usize::try_from(self.used).expect("invariant: slot count fits in usize")
    }

    fn live(&self) -> usize {
        usize::try_from(self.live).expect("invariant: live slot count fits in usize")
    }

    fn slot(&self, id: Id) -> Option<&Slot> {
        let index = usize::try_from(id).ok()?;
        self.chunks.get(index / CHUNK)?.get(index % CHUNK)
    }

    fn is_live(&self, id: Id) -> bool {
        self.slot(id).is_some_and(Slot::live)
    }

    fn get(&self, id: Id) -> &Slot {
        self.slot(id)
            .expect("invariant: an entry's slot is in the slab")
    }

    fn get_mut(&mut self, id: Id) -> &mut Slot {
        let index = usize::try_from(id).expect("invariant: a slot's number is a usize");
        self.chunks
            .get_mut(index / CHUNK)
            .and_then(|chunk| chunk.get_mut(index % CHUNK))
            .expect("invariant: an entry's slot is in the slab")
    }

    fn prefix_str(&self, prefix: u8) -> &str {
        if prefix == 0 {
            ""
        } else {
            self.prefixes
                .as_deref()
                .expect("invariant: non-zero prefix requires prefix table")
                .get(prefix)
        }
    }

    fn identity_eq(&self, slot: &Slot, identity: &str) -> bool {
        identity.strip_prefix(self.prefix_str(slot.prefix)) == Some(slot.suffix())
    }

    fn hash_parts(&self, prefix: &str, suffix: &str) -> u64 {
        let mut hasher = self.hasher.build_hasher();
        hasher.write(prefix.as_bytes());
        hasher.write(suffix.as_bytes());
        hasher.write_u8(0xff);
        hasher.finish()
    }

    fn hash(&self, identity: &str) -> u64 {
        self.hash_parts("", identity)
    }

    fn hash_of(&self, id: Id) -> u64 {
        let slot = self.get(id);
        self.hash_parts(self.prefix_str(slot.prefix), slot.suffix())
    }

    fn intern_prefix(&mut self, prefix: &str) -> u8 {
        self.prefixes.get_or_insert_default().intern(prefix)
    }

    fn texts_total(&self) -> usize {
        self.texts + self.prefixes.as_deref().map_or(0, |table| table.bytes)
    }

    /// Puts `slot` in a free slot, or a new one; answers its number.
    fn put(&mut self, slot: Slot) -> Id {
        self.live += 1;
        self.texts += slot.text.len();
        if self.free != NONE {
            let id = self.free;
            let free = self.get_mut(id);
            let next = free.at;
            *free = slot;
            self.free = next;
            return id;
        }
        let id = self.used;
        assert!(
            id != NONE,
            "invariant: memory holds fewer than 2^32 entries"
        );
        if self.chunks.last().is_none_or(|chunk| chunk.len() == CHUNK) {
            let first = self.chunks.is_empty();
            self.chunks
                .push(Vec::with_capacity(if first { 4 } else { CHUNK }));
        }
        let chunk = self
            .chunks
            .last_mut()
            .expect("invariant: the slab has a chunk with room");
        if chunk.len() == chunk.capacity() {
            chunk.reserve_exact((2 * chunk.len()).clamp(4, CHUNK) - chunk.len());
        }
        chunk.push(slot);
        self.used += 1;
        id
    }

    /// Empties slot `id`, optionally deferring reuse until the next writer job.
    fn take_raw(&mut self, id: Id, track_freed: bool) {
        let slot = std::mem::replace(self.get_mut(id), Slot::free(NONE));
        self.live -= 1;
        self.texts -= slot.text.len();
        if slot.prefix != 0
            && let Some(prefixes) = self.prefixes.as_deref_mut()
        {
            prefixes.release(slot.prefix);
        }
        if track_freed {
            self.freed.push(id);
        }
    }

    /// Frees the slots freed while the job that ran before held them.
    fn reuse(&mut self) {
        let mut freed = std::mem::take(&mut self.freed);
        for id in freed.drain(..) {
            self.get_mut(id).at = self.free;
            self.free = id;
        }
        self.freed = freed;
    }

    /// The slots the chunks have room for.
    fn room(&self) -> usize {
        self.chunks.iter().map(Vec::capacity).sum()
    }

    /// The slots the chunks would keep holding `live` entries: [`ample`]
    /// of them in the first chunk, and whole chunks past it.
    fn least(live: usize) -> (usize, usize) {
        let slots = ample(live);
        let chunks = slots.div_ceil(CHUNK);
        (if chunks > 1 { chunks * CHUNK } else { slots }, chunks)
    }

    fn forwarded(&self, id: Id) -> Id {
        if let Some(slot) = self.slot(id)
            && slot.state() == State::Moved
        {
            slot.at
        } else {
            id
        }
    }
}

/// Contiguous run of slot IDs `start..start + len` queued under the same commit
/// `tag` in [`WrittenQueue`] (#3488).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WrittenRun {
    tag: u64,
    start: Id,
    len: u32,
}

/// Run-length encoded queue of written entries ordered by insertion position.
#[derive(Debug)]
struct WrittenQueue {
    runs: VecDeque<WrittenRun>,
    /// Low 32 bits of the front place's position (matching [`Slot::at`]).
    head: u32,
    len: u32,
}

impl WrittenQueue {
    fn new() -> Self {
        Self {
            runs: VecDeque::new(),
            head: 0,
            len: 0,
        }
    }

    fn back(&self) -> u32 {
        self.head.wrapping_add(self.len)
    }

    fn push_back(&mut self, tag: u64, id: Id) -> u32 {
        let at = self.back();
        if let Some(back) = self.runs.back_mut()
            && back.tag == tag
            && back.start.checked_add(back.len) == Some(id)
            && let Some(next_len) = back.len.checked_add(1)
        {
            back.len = next_len;
        } else {
            self.runs.push_back(WrittenRun {
                tag,
                start: id,
                len: 1,
            });
        }
        self.len = self
            .len
            .checked_add(1)
            .expect("invariant: written queue holds fewer than 2^32 entries");
        at
    }

    fn pop_back(&mut self) {
        if let Some(back) = self.runs.back_mut() {
            back.len -= 1;
            if back.len == 0 {
                self.runs.pop_back();
            }
            self.len -= 1;
        }
    }

    fn pop_front_before(&mut self, committed: u64) -> Option<(Id, u32)> {
        let front = self.runs.front_mut()?;
        if front.tag >= committed {
            return None;
        }
        let id = front.start;
        let position = self.head;
        front.start += 1;
        front.len -= 1;
        if front.len == 0 {
            self.runs.pop_front();
        }
        self.head = self.head.wrapping_add(1);
        self.len -= 1;
        Some((id, position))
    }

    fn at(&self, at: u32) -> Option<Id> {
        let mut offset = at.wrapping_sub(self.head);
        if offset >= self.len {
            return None;
        }
        for run in &self.runs {
            if offset < run.len {
                return Some(run.start + offset);
            }
            offset -= run.len;
        }
        None
    }

    fn remap(&mut self, mut forward: impl FnMut(Id) -> Id) {
        if self.runs.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.runs);
        let head = self.head;
        self.len = 0;
        for run in old {
            for offset in 0..run.len {
                let id = forward(run.start + offset);
                self.push_back(run.tag, id);
            }
        }
        self.head = head;
    }

    fn container_bytes(&self) -> usize {
        self.runs.capacity() * size_of::<WrittenRun>()
    }

    fn least_bytes(&self) -> usize {
        ample(self.runs.len()) * size_of::<WrittenRun>()
    }

    fn shrink(&mut self) {
        self.runs.shrink_to(ample(self.runs.len()));
    }
}

/// A queue of places, each told by its position: the head's, then one
/// more for each place behind it.
#[derive(Debug)]
struct Queue<T> {
    places: VecDeque<T>,
    head: u64,
}

impl<T> Queue<T> {
    fn new() -> Self {
        Self {
            places: VecDeque::new(),
            // Room below for the places read as the crawl opens, which
            // go in front.
            head: 1 << 63,
        }
    }

    /// The place at the position whose low 32 bits are `at`, if it is
    /// in the queue.
    fn at(&self, at: u32) -> Option<&T> {
        self.places
            .get(usize::try_from(at.wrapping_sub(low(self.head))).ok()?)
    }

    /// The position of the next place behind the others.
    fn back(&self) -> u64 {
        self.head + u64::try_from(self.places.len()).unwrap_or(u64::MAX)
    }
}

/// The low 32 bits of a place's position, which its slot keeps.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a place is told by its position's low 32 bits"
)]
const fn low(position: u64) -> u32 {
    position as u32
}

/// The entries memory holds, each space's table finding them by
/// identity, and the queues of those the writer wrote, in the order it
/// did, and of those the file holds, the first to leave first.
#[derive(Debug)]
pub(super) struct Entries {
    slab: Slab,
    visited: HashTable<Id>,
    /// Each learned identity with the rule that took its last parameter
    /// away.
    learned: HashTable<(Id, i64)>,
    seeds: HashTable<Id>,
    /// Each entry a writer job wrote, with the commits acknowledged as it
    /// did, run-length encoded across contiguous slot IDs.
    written: WrittenQueue,
    resident: Queue<Id>,
}

impl Entries {
    pub(super) fn new(mut entropy: Entropy) -> Self {
        Self {
            slab: Slab {
                chunks: Vec::new(),
                used: 0,
                free: NONE,
                live: 0,
                freed: Vec::new(),
                texts: 0,
                prefixes: None,
                hasher: KeyedSipHash13::from_entropy(&mut entropy),
            },
            visited: HashTable::new(),
            learned: HashTable::new(),
            seeds: HashTable::new(),
            written: WrittenQueue::new(),
            resident: Queue::new(),
        }
    }

    /// Whether the slab holds any freed/uncompacted slots below `used`.
    pub(super) fn has_free_slots(&self) -> bool {
        self.slab.live < self.slab.used
    }

    /// The entry held for `identity` in `space`.
    pub(super) fn find(&self, space: Space, identity: &str) -> Option<Id> {
        let hash = self.slab.hash(identity);
        let slab = &self.slab;
        let is = |id: Id| slab.identity_eq(slab.get(id), identity);
        match space {
            Space::Visited => self.visited.find(hash, |&id| is(id)).copied(),
            Space::Learned => self
                .learned
                .find(hash, |&(id, _)| is(id))
                .map(|&(id, _)| id),
            Space::Seed => self.seeds.find(hash, |&id| is(id)).copied(),
        }
    }

    /// The rule, crawl request and state of the learned identity
    /// `identity`.
    pub(super) fn learned(&self, identity: &str) -> Option<(i64, &str, State)> {
        let hash = self.slab.hash(identity);
        let &(id, rule) = self.learned.find(hash, |&(id, _)| {
            self.slab.identity_eq(self.slab.get(id), identity)
        })?;
        Some((rule, self.visitor(id), self.state(id)))
    }

    /// Each learned identity held, with its state.
    pub(super) fn every_learned(&self) -> impl Iterator<Item = (Id, &str, State)> {
        self.learned.iter().map(|&(id, _)| {
            let slot = self.slab.get(id);
            debug_assert_eq!(slot.prefix, 0, "learned identities stay inline");
            (id, slot.suffix(), slot.state())
        })
    }

    /// The crawl request entry `id` was visited for; empty for a seed's
    /// measure.
    pub(super) fn visitor(&self, id: Id) -> &str {
        let slot = self.slab.get(id);
        &slot.text[..usize::from(slot.visitor)]
    }

    pub(super) fn state(&self, id: Id) -> State {
        self.slab.get(id).state()
    }

    /// Holds `identity` in `space`, with `rule` for a learned identity,
    /// as visited for `crawl_request`, in `state`, which names no queue.
    pub(super) fn insert(
        &mut self,
        space: Space,
        (identity, rule): (&str, i64),
        crawl_request: &str,
        state: State,
    ) -> Id {
        let visitor = u16::try_from(crawl_request.len())
            .expect("invariant: a crawl request's text is shorter than 64 KiB");
        let (prefix_code, suffix) = if space == Space::Visited
            && let Some((prefix, suffix)) = split_url_prefix(identity)
        {
            let code = self.slab.intern_prefix(prefix);
            if code != 0 {
                (code, suffix)
            } else {
                (0, identity)
            }
        } else {
            (0, identity)
        };
        let mut text = String::with_capacity(crawl_request.len() + suffix.len());
        text.push_str(crawl_request);
        text.push_str(suffix);
        let id = self.slab.put(Slot {
            text: text.into_boxed_str(),
            at: 0,
            visitor,
            prefix: prefix_code,
            flags: pack_flags(space, state),
        });
        let hash = self.slab.hash(identity);
        let slab = &self.slab;
        match space {
            Space::Visited => {
                self.visited.insert_unique(hash, id, |&id| slab.hash_of(id));
            }
            Space::Learned => {
                self.learned
                    .insert_unique(hash, (id, rule), |&(id, _)| slab.hash_of(id));
            }
            Space::Seed => {
                self.seeds.insert_unique(hash, id, |&id| slab.hash_of(id));
            }
        }
        id
    }

    /// Takes entry `id` out of memory, if it is held.
    pub(super) fn remove(&mut self, id: Id) {
        self.take_out_raw(id, true);
    }

    /// Takes entry `id` out of memory, if it is held: answers its space.
    fn take_out_raw(&mut self, id: Id, track_freed: bool) -> Option<Space> {
        let slot = self.slab.slot(id).filter(|slot| slot.live())?;
        let space = slot.space();
        let hash = self.slab.hash_of(id);
        let found = match space {
            Space::Visited => self
                .visited
                .find_entry(hash, |&held| held == id)
                .map(|entry| entry.remove().0)
                .is_ok(),
            Space::Learned => self
                .learned
                .find_entry(hash, |&(held, _)| held == id)
                .map(|entry| entry.remove().0.0)
                .is_ok(),
            Space::Seed => self
                .seeds
                .find_entry(hash, |&held| held == id)
                .map(|entry| entry.remove().0)
                .is_ok(),
        };
        assert!(found, "invariant: a held entry is in its space's table");
        self.slab.take_raw(id, track_freed);
        Some(space)
    }

    /// Makes a chain's pending end an entry in no queue yet.
    pub(super) fn unplace(&mut self, id: Id) {
        self.slab.get_mut(id).set_state(State::Unplaced);
    }

    /// Where entry `id` is, which a writer job's failure puts back.
    pub(super) fn before(&self, id: Id) -> Before {
        let slot = self.slab.get(id);
        match slot.state() {
            state @ (State::Written | State::Resident) => Before::Placed(state, slot.at),
            State::Free | State::Pending | State::Unplaced | State::Moved => Before::Absent,
        }
    }

    /// Puts entry `id` back in the place `before` names, if it is held,
    /// or behind the others the file holds when that place left its
    /// queue: the file holds it by then.
    pub(super) fn restore(&mut self, id: Id, before: Before) {
        let Before::Placed(state, at) = before else {
            return;
        };
        if !self.slab.is_live(id) {
            return;
        }
        let stands = match state {
            State::Written => self.written.at(at) == Some(id),
            State::Resident => self.resident.at(at).is_some_and(|&held| held == id),
            State::Free | State::Pending | State::Unplaced | State::Moved => false,
        };
        if stands {
            let slot = self.slab.get_mut(id);
            slot.set_state(state);
            slot.at = at;
        } else {
            self.push_resident(id);
        }
    }

    /// Queues entry `id` as written under `tag`.
    pub(super) fn push_written(&mut self, id: Id, tag: u64) {
        let at = self.written.push_back(tag, id);
        let slot = self.slab.get_mut(id);
        slot.set_state(State::Written);
        slot.at = at;
    }

    /// Takes back the last entry queued as written.
    pub(super) fn pop_written(&mut self) {
        self.written.pop_back();
    }

    /// Queues entry `id` behind the others the file holds.
    pub(super) fn push_resident(&mut self, id: Id) {
        let at = low(self.resident.back());
        self.resident.places.push_back(id);
        let slot = self.slab.get_mut(id);
        slot.set_state(State::Resident);
        slot.at = at;
    }

    /// Queues entry `id` before the others the file holds.
    pub(super) fn push_resident_front(&mut self, id: Id) {
        self.resident.head -= 1;
        self.resident.places.push_front(id);
        let slot = self.slab.get_mut(id);
        slot.set_state(State::Resident);
        slot.at = low(self.resident.head);
    }

    /// Whether the place at `position` stands for entry `id` in `state`.
    fn stands(&self, id: Id, state: State, position: u64) -> bool {
        self.slab
            .slot(id)
            .is_some_and(|slot| slot.state() == state && slot.at == low(position))
    }

    /// Moves each entry written under a tag below `committed`, which the
    /// file holds, behind those it holds.
    pub(super) fn prune(&mut self, committed: u64) {
        while let Some((id, position)) = self.written.pop_front_before(committed) {
            if self.stands(id, State::Written, u64::from(position)) {
                self.push_resident(id);
            }
        }
    }

    /// Evicts each committed written entry directly when `budget.room() == 0`,
    /// avoiding temporary `resident` and `slab.freed` growth (#3488).
    ///
    /// When this returns `true`, callers MUST call [`Self::shrink`] with
    /// `force_compact = true` before reusing slots.
    pub(super) fn prune_evicting(
        &mut self,
        committed: u64,
        mut on_evict: impl FnMut(Space),
    ) -> bool {
        let mut evicted = false;
        while let Some((id, position)) = self.written.pop_front_before(committed) {
            if self.stands(id, State::Written, u64::from(position))
                && let Some(space) = self.take_out_raw(id, false)
            {
                on_evict(space);
                evicted = true;
            }
        }
        evicted
    }

    /// Takes the oldest entry the file holds out of memory, with the
    /// places before its own that no longer stand: answers its space, or
    /// none when memory holds none the file holds.
    pub(super) fn evict(&mut self) -> Option<Space> {
        loop {
            let id = self.resident.places.pop_front()?;
            let position = self.resident.head;
            self.resident.head += 1;
            if self.stands(id, State::Resident, position) {
                return self.take_out_raw(id, true);
            }
        }
    }

    /// Frees the slots freed while the writer job that ran before held
    /// them, as the next begins.
    pub(super) fn reuse(&mut self) {
        self.slab.reuse();
    }

    /// The bytes the entries' texts (and interned origin prefixes) allocate.
    pub(super) fn texts(&self) -> u64 {
        u64::try_from(self.slab.texts_total()).unwrap_or(u64::MAX)
    }

    /// The bytes allocated by the slab, tables and queues. Deletion can
    /// reduce a table's reported capacity without releasing any buckets.
    pub(super) fn containers(&self) -> u64 {
        let slab = self.slab.room() * size_of::<Slot>()
            + self.slab.chunks.capacity() * size_of::<Vec<Slot>>()
            + self.slab.freed.capacity() * size_of::<Id>()
            + self
                .slab
                .prefixes
                .as_deref()
                .map_or(0, PrefixTable::container_bytes);
        let bytes = slab
            + self.visited.allocation_size()
            + self.learned.allocation_size()
            + self.seeds.allocation_size()
            + self.written.container_bytes()
            + self.resident.places.capacity() * size_of::<Id>();
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }

    /// The bytes they would take keeping only the room they need
    /// ([`ample`]), with `queued` more in the resident queue.
    pub(super) fn least(&self, queued: usize) -> u64 {
        let live = self.slab.live();
        let (slots, chunks) = Slab::least(live);
        let prefixes = if live == 0 {
            0
        } else {
            self.slab
                .prefixes
                .as_deref()
                .map_or(0, PrefixTable::least_bytes)
        };
        let bytes = slots * size_of::<Slot>()
            + chunks * size_of::<Vec<Slot>>()
            + prefixes
            + hash_table_bytes::<Id>(ample(self.visited.len()))
            + hash_table_bytes::<(Id, i64)>(ample(self.learned.len()))
            + hash_table_bytes::<Id>(ample(self.seeds.len()))
            + self.written.least_bytes()
            + ample(self.resident.places.len() + queued) * size_of::<Id>();
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }

    /// Gives back the room the slab, tables and queues keep past what
    /// they need ([`ample`]), moving entries to fill the slots freed, and
    /// the slot of each entry `journal` names with them.
    pub(super) fn shrink(&mut self, journal: &mut Vec<JournalEntry>, force_compact: bool) {
        if force_compact
            || self.slab.room() > Slab::least(self.slab.live()).0
            || self.slab.freed.capacity() > 0
        {
            self.compact(journal);
        } else {
            self.slab.chunks.shrink_to(ample(self.slab.chunks.len()));
        }
        if self
            .slab
            .prefixes
            .as_deref_mut()
            .is_some_and(PrefixTable::shrink)
        {
            self.slab.prefixes = None;
        }
        let slab = &self.slab;
        self.visited
            .shrink_to(ample(self.visited.len()), |&id| slab.hash_of(id));
        self.learned
            .shrink_to(ample(self.learned.len()), |&(id, _)| slab.hash_of(id));
        self.seeds
            .shrink_to(ample(self.seeds.len()), |&id| slab.hash_of(id));
        self.written.shrink();
        self.compact_resident();
        self.resident
            .places
            .shrink_to(ample(self.resident.places.len()));
    }

    /// Drops stale (non-standing) entries from `resident`, preserving the
    /// relative order of standing entries and updating their `at` positions.
    fn compact_resident(&mut self) {
        let head = self.resident.head;
        let len = self.resident.places.len();
        let mut write = 0;
        for read in 0..len {
            let id = self.resident.places[read];
            let old_pos = head + u64::try_from(read).unwrap_or(u64::MAX);
            if self.stands(id, State::Resident, old_pos) {
                if write != read {
                    self.resident.places[write] = id;
                    let new_pos = head + u64::try_from(write).unwrap_or(u64::MAX);
                    self.slab.get_mut(id).at = low(new_pos);
                }
                write += 1;
            }
        }
        self.resident.places.truncate(write);
    }

    /// Moves the last entries into the free slots below them, until the
    /// first `live` slots hold every entry, then gives back the slots
    /// past them.
    fn compact(&mut self, journal: &mut Vec<JournalEntry>) {
        prune_dead_journal(&self.slab, journal);
        let number =
            |index: usize| Id::try_from(index).expect("invariant: a slot's number is an Id");
        let (mut low_end, mut high_end) = (0, self.slab.used());
        let mut moved_any = false;
        loop {
            while low_end < high_end && self.slab.get(number(low_end)).live() {
                low_end += 1;
            }
            while high_end > low_end && !self.slab.get(number(high_end - 1)).live() {
                high_end -= 1;
            }
            if low_end >= high_end {
                break;
            }
            moved_any = true;
            let (from, to) = (number(high_end - 1), number(low_end));
            let moved = std::mem::replace(
                self.slab.get_mut(from),
                Slot {
                    flags: pack_flags(Space::Visited, State::Moved),
                    ..Slot::free(to)
                },
            );
            let space = moved.space();
            let hash = self
                .slab
                .hash_parts(self.slab.prefix_str(moved.prefix), moved.suffix());
            *self.slab.get_mut(to) = moved;
            let found = match space {
                Space::Visited => self
                    .visited
                    .find_mut(hash, |&id| id == from)
                    .map(|id| *id = to),
                Space::Learned => self
                    .learned
                    .find_mut(hash, |&(id, _)| id == from)
                    .map(|(id, _)| *id = to),
                Space::Seed => self
                    .seeds
                    .find_mut(hash, |&id| id == from)
                    .map(|id| *id = to),
            };
            found.expect("invariant: a held entry is in its space's table");
        }
        if moved_any {
            let slab = &self.slab;
            self.written.remap(|id| slab.forwarded(id));
            self.resident
                .places
                .iter_mut()
                .for_each(|id| *id = slab.forwarded(*id));
            remap_journal(slab, journal);
        }
        let live = self.slab.live();
        let chunks = live.div_ceil(CHUNK);
        self.slab.chunks.truncate(chunks);
        self.slab.chunks.shrink_to(ample(chunks));
        if let Some(last) = self.slab.chunks.last_mut() {
            last.truncate(live - (chunks - 1) * CHUNK);
            if chunks == 1 {
                last.shrink_to(ample(live));
            }
        }
        if live == 0 {
            self.slab.prefixes = None;
        }
        self.slab.used = self.slab.live;
        self.slab.free = NONE;
        self.slab.freed = Vec::new();
    }
}

/// Drops journal entries for slots that already left memory before compaction
/// moves surviving entries into those slot numbers.
fn prune_dead_journal(slab: &Slab, journal: &mut Vec<JournalEntry>) {
    if journal.is_empty() {
        return;
    }
    if slab.live == 0 {
        journal.clear();
        return;
    }
    let any_dead = journal.iter().any(|&entry| match entry {
        JournalEntry::AbsentRun { start, len } => (start..start + len).any(|id| !slab.is_live(id)),
        JournalEntry::Placed { id, .. } => !slab.is_live(id),
    });
    if !any_dead {
        return;
    }
    let old = std::mem::take(journal);
    for entry in old {
        match entry {
            JournalEntry::AbsentRun { start, len } => {
                for id in start..start + len {
                    if slab.is_live(id) {
                        push_journal_entry(journal, id, Before::Absent);
                    }
                }
            }
            JournalEntry::Placed { id, state, at } => {
                if slab.is_live(id) {
                    push_journal_entry(journal, id, Before::Placed(state, at));
                }
            }
        }
    }
}

/// Remaps surviving journal entries through `State::Moved` forwarding pointers.
fn remap_journal(slab: &Slab, journal: &mut Vec<JournalEntry>) {
    if journal.is_empty() {
        return;
    }
    let old = std::mem::take(journal);
    for entry in old {
        match entry {
            JournalEntry::AbsentRun { start, len } => {
                for id in start..start + len {
                    push_journal_entry(journal, slab.forwarded(id), Before::Absent);
                }
            }
            JournalEntry::Placed { id, state, at } => {
                push_journal_entry(journal, slab.forwarded(id), Before::Placed(state, at));
            }
        }
    }
}

/// The room a container holding `len` entries keeps once it gives back
/// what it does not need: an eighth more, and one, so the next entries
/// fill it before it grows. Without it a full memory would give back its
/// room at one lock and grow again at the next admission, rebuilding a
/// table each time; with it, at most once in an eighth of what it holds.
pub(super) fn ample(len: usize) -> usize {
    if len == 0 { 0 } else { len + len / 8 + 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::visited(Space::Visited)]
    #[case::learned(Space::Learned)]
    #[case::seeds(Space::Seed)]
    fn pruning_a_cluster_keeps_the_table_charged_until_shrink(#[case] space: Space) {
        let seed = goodfetch_test_support::TestEnv::new().seed();
        #[expect(
            clippy::disallowed_methods,
            reason = "replay table placement with the test environment's seed (ADR 0062)"
        )]
        let mut entries = Entries::new(Entropy::seeded(seed));
        // Fill a 32-bucket table from one starting bucket so pruning leaves
        // tombstones even when the test seed changes.
        let hasher = entries.slab.hasher;
        let cluster: Vec<_> = (0..65_536)
            .map(|key| key.to_string())
            .filter(|key| hasher.hash_one(key).is_multiple_of(32))
            .take(28)
            .collect();
        assert_eq!(cluster.len(), 28);
        for key in cluster {
            let id = entries.insert(space, (&key, 1), "", State::Unplaced);
            entries.push_written(id, 1);
        }
        let allocated = entries.containers();

        entries.prune_evicting(2, |_| {});

        assert_eq!(entries.texts(), 0);
        assert_eq!(entries.containers(), allocated);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test verifies deterministic Entropy::seeded(1) against Entropy::from_os() (ADR 0059)"
    )]
    fn keyed_siphash13_matches_same_seed_and_differs_across_os_instances() {
        let seeded_a = KeyedSipHash13::from_entropy(&mut Entropy::seeded(1));
        let seeded_b = KeyedSipHash13::from_entropy(&mut Entropy::seeded(1));
        let seeded_other = KeyedSipHash13::from_entropy(&mut Entropy::seeded(2));
        let os_a = KeyedSipHash13::from_entropy(&mut Entropy::from_os().unwrap());
        let os_b = KeyedSipHash13::from_entropy(&mut Entropy::from_os().unwrap());

        let sample = [
            "https://shop.test/aisle-0/item-0",
            "https://shop.test/aisle-1/item-1",
            "https://shop.test/aisle-2/item-2",
            "https://shop.test/aisle-3/item-3",
        ];
        for identity in sample {
            assert_eq!(seeded_a.hash_one(identity), seeded_b.hash_one(identity));
        }
        assert!(
            sample
                .iter()
                .any(|identity| seeded_a.hash_one(identity) != seeded_other.hash_one(identity)),
            "different Entropy seeds must produce different hash keys"
        );
        assert!(
            sample
                .iter()
                .any(|identity| os_a.hash_one(identity) != os_b.hash_one(identity)),
            "independent Entropy::from_os() instances must produce different hash keys"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test uses deterministic Entropy::seeded (ADR 0059)"
    )]
    fn hash_parts_matches_unsplit_identity_across_split_boundaries() {
        let entries = Entries::new(Entropy::seeded(7));
        let identity = "GET https://shop.test/aisle-42/item-98765?sort=asc";
        let whole = entries.slab.hash(identity);
        assert_eq!(whole, entries.slab.hasher.hash_one(identity));
        for split in 0..=identity.len() {
            let (prefix, suffix) = identity.split_at(split);
            assert_eq!(
                entries.slab.hash_parts(prefix, suffix),
                whole,
                "split at {split}"
            );
        }
    }

    #[test]
    fn written_queue_rle_merges_reads_pops_and_remaps() {
        let mut queue = WrittenQueue::new();
        let p0 = queue.push_back(1, 0);
        let p1 = queue.push_back(1, 1);
        let p2 = queue.push_back(1, 2);
        let p3 = queue.push_back(1, 5);
        let p4 = queue.push_back(2, 6);
        assert_eq!(queue.runs.len(), 3);
        assert_eq!(queue.at(p0), Some(0));
        assert_eq!(queue.at(p1), Some(1));
        assert_eq!(queue.at(p2), Some(2));
        assert_eq!(queue.at(p3), Some(5));
        assert_eq!(queue.at(p4), Some(6));

        queue.pop_back();
        assert_eq!(queue.at(p4), None);
        assert_eq!(queue.runs.len(), 2);

        // Forwarding 5 -> 3 merges into the earlier contiguous run under tag 1.
        queue.remap(|id| if id == 5 { 3 } else { id });
        assert_eq!(queue.runs.len(), 1);
        assert_eq!(queue.at(p3), Some(3));

        let popped: Vec<_> = std::iter::from_fn(|| queue.pop_front_before(2))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(popped, vec![0, 1, 2, 3]);
        assert!(queue.runs.is_empty());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test uses deterministic Entropy::seeded (ADR 0059)"
    )]
    fn journal_rle_compacts_dead_middle_and_remaps_moved_tail() {
        let mut entries = Entries::new(Entropy::seeded(3));
        let mut journal = Vec::new();
        let ids: Vec<_> = (0..5)
            .map(|index| {
                let id = entries.insert(
                    Space::Visited,
                    (&format!("GET https://shop.test/item-{index}"), 0),
                    &index.to_string(),
                    State::Unplaced,
                );
                entries.push_written(id, 1);
                push_journal_entry(&mut journal, id, Before::Absent);
                id
            })
            .collect();
        assert_eq!(journal, vec![JournalEntry::AbsentRun { start: 0, len: 5 }]);

        // Remove slot 2; compaction moves slot 4 into slot 2 and drops dead 2.
        entries.remove(ids[2]);
        entries.shrink(&mut journal, true);

        let expanded: Vec<Id> = journal
            .into_iter()
            .flat_map(|entry| match entry {
                JournalEntry::AbsentRun { start, len } => (start..start + len).collect::<Vec<_>>(),
                JournalEntry::Placed { id, .. } => vec![id],
            })
            .collect();
        assert_eq!(expanded, vec![0, 1, 3, 2]);
        assert_eq!(
            entries.find(Space::Visited, "GET https://shop.test/item-4"),
            Some(2)
        );
        assert_eq!(
            entries.find(Space::Visited, "GET https://shop.test/item-2"),
            None
        );
    }

    #[test]
    fn prefix_table_releases_reuses_and_falls_back_past_cap() {
        let mut table = PrefixTable::default();
        let first = table.intern("GET https://origin-0.test/");
        assert_eq!(first, 1);
        assert_eq!(table.intern("GET https://origin-0.test/"), 1);
        table.release(first);
        assert_eq!(table.slots[0].refs, 1);
        table.release(first);
        assert_eq!(table.bytes, 0);

        let reused = table.intern("GET https://reused.test/");
        assert_eq!(reused, 1);
        for index in 1..MAX_PREFIXES {
            assert_ne!(
                table.intern(&format!("GET https://origin-{index}.test/")),
                0
            );
        }
        assert_eq!(table.intern("GET https://overflow.test/"), 0);
    }
}
