//! Host buffers cut from heaps of ours, for the buffers a frame makes and
//! lets go.
//!
//! A committed buffer is an allocation of the graphics kernel's on
//! Microsoft's runtime (`crate::made`): made and freed every frame by the
//! hundred, they keep the card at paging work. A placed buffer is a piece of
//! a heap that stays: making one maps nothing, and letting it go gives its
//! piece back for the next. vkd3d-proton cuts its buffers so by itself.
//!
//! A piece is whole multiples of 64 KiB, the alignment D3D12 places a
//! buffer on; it is given back when the host destroys the buffer, by a
//! private-data object of the buffer's that the host releases then (as
//! `crate::host`'s `Gone`). The layer lets a buffer go only once the
//! submissions that name it have finished (`crate::host::retire`, a list's
//! reset), so a piece is never taken again while the card may use it.
//!
//! What a piece holds when it is taken again is what the buffer before it
//! held: a committed buffer starts zeroed, a placed one does not. So only
//! buffers whose taker writes every byte it reads later are cut here: upload
//! memory the CPU fills, read-back buffers a copy fills, ray tracing's
//! structures, scratch, decoded inputs, instance arrays and compacted sizes
//! (zeroed by their maker), and a list's indirect arguments. Host copies of
//! title memory, which are read where nothing was written, stay committed
//! (the fed graphics heap's is placed over a heap of its own, new and
//! zeroed: `Host::uav_buffer_in_heap`).
//!
//! A piece may also be taken with no buffer in it ([`Tiles`]): the memory
//! that tiles of a reserved buffer are mapped to, ray tracing's structure
//! memory and positions' pool (`crate::sparse`), whose takers write every
//! byte before it is read too.
//!
//! **Heaps go back.** A piece is taken from the fullest heap that has room
//! for it, so that pieces gather in few heaps and the others empty. A heap
//! with every piece free is released, but for one spare of each kind kept
//! empty for the next buffers: made and let go every frame, they would
//! otherwise make and release a heap at the boundary, also while the card's
//! use is past the layer's target, where it stays on a small card. The spare
//! too is released once it has stayed empty for `LARP_HEAP_SPARE_SECS`
//! (5 s; [`second`]), so a kind whose buffers stopped coming holds no heap.
//! A heap's number stays its own while it lives (pieces name it); a released
//! one's number is taken by the next heap made. Releasing is safe once every
//! piece is free: a buffer's piece is given back when the host destroys the
//! buffer, and a [`Tiles`] only once no tile is mapped to it and no
//! submission may use it.
//!
//! **The lock.** `POOLS` protects the table of heaps and their free pieces.
//! The driver call that makes a heap is made with no lock held; the heap is
//! installed under the lock afterwards, its number looked for again there
//! ([`take`]). A heap is released after the lock is let go ([`put_back`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's size, and the largest buffer cut from one (larger ones are
/// committed, as before). 64 MiB: at 128 a drive on an RX 7700 XT left
/// about 600 MB free in these heaps on the card, each heap kept for the
/// long-lived pieces in it (ray tracing's structures, positions' pool).
const HEAP: u64 = 64 << 20;
const MOST: u64 = 32 << 20;

/// A heap's size for `kind`: [`Kind::Zeroed`]'s are smaller
/// (`LARP_ZEROED_HEAP_MB`, 4 to 64, 16 by default). Their pieces are at most
/// [`ZEROED_MOST`] and mostly live long (the host copies of title memory), so
/// one left in a heap keeps the whole heap: the smaller the heaps, the less a
/// few such pieces hold. Read-back and shared heaps are [`MOST`]: room for
/// the largest piece without keeping a full heap for the few small read-back
/// and shared buffers of play.
fn heap_size(kind: Kind) -> u64 {
    match kind {
        Kind::Card | Kind::Upload | Kind::Brief => return HEAP,
        Kind::ReadBack | Kind::Shared => return MOST,
        Kind::Zeroed => {}
    }
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("LARP_ZEROED_HEAP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|mb| (4..=64).contains(mb))
            .unwrap_or(16)
            << 20
    })
}

/// How long a kind's spare heap may stay empty before it is released
/// (`LARP_HEAP_SPARE_SECS`, 5 by default; `0` keeps it, as before).
fn spare_secs() -> u64 {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SECS.get_or_init(|| {
        std::env::var("LARP_HEAP_SPARE_SECS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(5)
    })
}
/// What a buffer is placed on (`D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`).
const STEP: u64 = 64 << 10;

/// Where a buffer's memory is and how it is reached.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Kind {
    /// The card's memory; shaders may write it.
    Card = 0,
    /// Upload memory, mapped for writing.
    Upload = 1,
    /// Read-back memory.
    ReadBack = 2,
    /// System memory the CPU maps (write-back) and shaders read and write
    /// (`Host::shared_buffer`'s).
    Shared = 3,
    /// The card's memory the CPU can also write (a GPU upload heap, with
    /// resizable BAR): pieces for buffers that must start zeroed
    /// ([`zeroed_buffer`]), cleared through the heap's mapping as they are
    /// taken.
    Zeroed = 4,
    /// The card's memory, as [`Kind::Card`], for buffers that live a
    /// submission or two (ray tracing's scratch, decoded inputs and
    /// instance arrays), in heaps of their own: among the long-lived pieces
    /// (structures, the tiles of reserved buffers) they left holes, and a
    /// heap made for a burst of them kept the long-lived pieces placed in
    /// it meanwhile. `LARP_CARD_SPLIT=0` places them with the others.
    Brief = 5,
}

const KINDS: usize = 6;

impl Kind {
    /// Whether a piece of `len` bytes fits in a heap of this kind.
    fn holds(self, len: u64) -> bool {
        len <= heap_size(self)
    }
    /// Where its heaps lie, for `crate::hostmem`.
    fn place(self) -> crate::hostmem::Place {
        if matches!(self, Kind::Card | Kind::Zeroed | Kind::Brief) {
            crate::hostmem::Place::Card
        } else {
            crate::hostmem::Place::Pc
        }
    }

    /// The kind whose heaps it is cut from: [`Kind::Brief`] is
    /// [`Kind::Card`] with `LARP_CARD_SPLIT=0`.
    fn heaps(self) -> Kind {
        static SPLIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if self == Kind::Brief
            && !*SPLIT.get_or_init(|| !std::env::var("LARP_CARD_SPLIT").is_ok_and(|v| v.trim() == "0"))
        {
            return Kind::Card;
        }
        self
    }
}

struct Heap {
    heap: ID3D12Heap,
    /// [`Kind::Zeroed`]: a buffer over the whole heap, mapped for writing,
    /// that pieces are cleared through; nothing on the card uses it.
    span: Option<(ID3D12Resource, *mut u8)>,
    /// Free pieces: offset to length, none touching another.
    free: BTreeMap<u64, u64>,
    /// Their bytes.
    free_bytes: u64,
    /// Its size ([`heap_size`]).
    size: u64,
    /// Since when every piece of it has been free.
    empty_since: Option<std::time::Instant>,
}

impl Heap {
    fn empty(&self) -> bool {
        all_free(self.size, self.free_bytes)
    }
}

/// Whether a heap of `capacity` bytes with `free_bytes` free has no piece
/// taken from it.
fn all_free(capacity: u64, free_bytes: u64) -> bool {
    free_bytes == capacity
}

/// The bytes of a heap of `capacity` that pieces hold.
#[cfg(any(feature = "diagnostics", test))]
fn live(capacity: u64, free_bytes: u64) -> u64 {
    capacity - free_bytes
}

#[derive(Default)]
struct Pool {
    /// By number; `None`: released, the number free for the next heap made.
    heaps: Vec<Option<Heap>>,
    /// Said once: no more heaps of this kind can be made.
    refused: bool,
    /// The free bytes of its heaps, and the least they were since the last
    /// [`line`]: what stayed free all that while.
    free: u64,
    low: u64,
}

impl Pool {
    fn less_free(&mut self, len: u64) {
        self.free -= len;
        self.low = self.low.min(self.free);
    }
}
// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Pool {}

static POOLS: Mutex<[Pool; KINDS]> = Mutex::new([const { Pool { heaps: Vec::new(), refused: false, free: 0, low: 0 } }; KINDS]);

/// Buffers placed, buffers given back, pieces lost (a buffer that took no
/// private data), heaps released.
static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn pools() -> std::sync::MutexGuard<'static, [Pool; KINDS]> {
    POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Live bytes and capacity of the heaps given, `None` being a released heap
/// (which counts for neither).
#[cfg(any(feature = "diagnostics", test))]
fn occupancy_of(heaps: impl IntoIterator<Item = Option<(u64, u64)>>) -> (u64, u64) {
    heaps.into_iter().flatten().fold((0, 0), |(used, capacity), (heap_capacity, free_bytes)| {
        (used + live(heap_capacity, free_bytes), capacity + heap_capacity)
    })
}

/// Live placed ranges and their backing heap capacity in bytes, by `Kind`.
#[cfg(feature = "diagnostics")]
pub(crate) fn occupancy() -> [(u64, u64); KINDS] {
    pools().each_ref().map(|pool| {
        occupancy_of(pool.heaps.iter().map(|heap| heap.as_ref().map(|h| (h.size, h.free_bytes))))
    })
}

/// A piece of `len` bytes of a heap of `kind`: the heap, its number and the
/// offset. Taken from the fullest heap with a free piece that long (module
/// comment, "Heaps go back"), first fit within it; a heap is made when none
/// has room. A piece larger than the kind's heap ([`heap_size`]) is
/// refused here: the caller is never handed a heap smaller than its piece.
///
/// `POOLS` protects the table only: the heap is made with no lock held, so
/// that heap creation never holds up the buffers the
/// host gives back ([`put_back`]) or another take that finds room. The made
/// heap is then installed under the lock, in a free number looked for again
/// (one may have been released meanwhile), with its first piece cut from it.
/// A heap is in `POOLS` only once installed, so nothing cuts from it or
/// releases it before. Two takes short of room at once make a heap each; one
/// that empties goes by the rule for empty heaps, as any other.
#[track_caller]
fn take(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    let (heap, number, at, _) = take_mapped(device, kind, len)?;
    Some((heap, number, at))
}

/// As [`take`], with the piece's address in the heap's mapping for a
/// [`Kind::Zeroed`] heap.
#[track_caller]
fn take_mapped(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64, Option<*mut u8>)> {
    if !kind.holds(len) {
        return None;
    }
    {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let fullest = pool
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let h = h.as_ref()?;
                let (&at, &n) = h.free.iter().find(|&(_, &n)| n >= len)?;
                Some((h.free_bytes, i, at, n))
            })
            .min_by_key(|&(free, ..)| free);
        if let Some((_, i, at, n)) = fullest
            && let Some(h) = pool.heaps[i].as_mut()
        {
            h.free.remove(&at);
            if n > len {
                h.free.insert(at + len, n - len);
            }
            h.free_bytes -= len;
            h.empty_since = None;
            // SAFETY: inside the heap's mapping.
            let data = h.span.as_ref().map(|&(_, d)| unsafe { d.add(at as usize) });
            let heap = h.heap.clone();
            pool.less_free(len);
            return Some((heap, i, at, data));
        }
        if pool.refused {
            return None;
        }
    }
    let size = heap_size(kind);
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: match kind {
            Kind::Card | Kind::Brief => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Kind::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            Kind::ReadBack => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            Kind::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
            Kind::Zeroed => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = { let _vt = crate::vramtrace::scope(crate::vramtrace::Site::Heap); unsafe { device.CreateHeap(&desc, &mut heap) } };
    let Some(heap) = made.ok().and(heap) else {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        if !pool.refused {
            pool.refused = true;
            tracing::warn!(kind = kind as usize, "no heap for placed buffers: buffers of this kind are committed from now on");
        }
        return None;
    };
    crate::made::at("heap of placed buffers", size);
    crate::hostmem::heap_of_pieces(kind.place(), size);
    if kind.place() == crate::hostmem::Place::Card {
        crate::vramtrace::counted(size);
    }
    crate::host::name(&heap, || "a heap of placed buffers".into());
    let span = if kind == Kind::Zeroed {
        let Some(span) = span_of(device, &heap, size) else {
            let mut pools = pools();
            let pool = &mut pools[kind as usize];
            if !pool.refused {
                pool.refused = true;
                tracing::warn!("zeroed placed buffers: a heap could not be mapped: committed from now on");
            }
            drop(pools);
            crate::hostmem::heap_of_pieces_gone(kind.place(), size);
            return None;
        };
        Some(span)
    } else {
        None
    };
    let data = span.as_ref().map(|&(_, d)| d);
    let mut free = BTreeMap::new();
    if size > len {
        free.insert(len, size - len);
    }
    let made = Heap { heap: heap.clone(), span, free, free_bytes: size - len, size, empty_since: None };
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    pool.free += size - len;
    let number = match pool.heaps.iter().position(Option::is_none) {
        Some(i) => {
            pool.heaps[i] = Some(made);
            i
        }
        None => {
            pool.heaps.push(Some(made));
            pool.heaps.len() - 1
        }
    };
    Some((heap, number, 0, data))
}

/// A buffer over the whole of `heap` (a GPU upload heap), mapped for
/// writing: what [`Kind::Zeroed`] pieces are cleared through.
fn span_of(device: &ID3D12Device, heap: &ID3D12Heap, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: a heap of ours; the buffer is only mapped, never used on the card.
    unsafe {
        device.CreatePlacedResource(heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made).ok()?;
        let span = made?;
        // An empty read range: the CPU only writes through it.
        span.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data)).ok()?;
        (!data.is_null()).then_some((span, data.cast()))
    }
}

/// Gives a placed buffer's piece back ([`put_back`]), counted.
fn give(kind: usize, heap: usize, at: u64, len: u64) {
    put_back(kind, heap, at, len);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// A piece free again: joined with the free pieces beside it. A heap it
/// leaves empty is released unless it is its kind's spare (module comment,
/// "Heaps go back").
fn put_back(kind: usize, heap: usize, mut at: u64, mut len: u64) {
    // The piece's own bytes: `len` grows by the free pieces it joins.
    let given = len;
    let released = {
        let mut pools = pools();
        let pool = &mut pools[kind];
        let Some(Some(h)) = pool.heaps.get_mut(heap) else { return };
        h.free_bytes += len;
        if h.empty() {
            h.empty_since = Some(std::time::Instant::now());
        }
        if let Some((&before, &n)) = h.free.range(..at).next_back()
            && before + n == at
        {
            h.free.remove(&before);
            at = before;
            len += n;
        }
        if let Some(&n) = h.free.get(&(at + len)) {
            h.free.remove(&(at + len));
            len += n;
        }
        h.free.insert(at, len);
        pool.free += given;
        let other_empty = || pool.heaps.iter().enumerate().any(|(i, h)| i != heap && h.as_ref().is_some_and(Heap::empty));
        if pool.heaps[heap].as_ref().is_some_and(Heap::empty) && other_empty() {
            let h = pool.heaps[heap].take();
            if let Some(h) = &h {
                pool.less_free(h.size);
            }
            h
        } else {
            None
        }
    };
    if let Some(h) = released {
        release(kind, h);
    }
}

/// Releases a heap taken out of its pool, with no lock held: the host's
/// release of the heap.
fn release(kind: usize, h: Heap) {
    crate::hostmem::heap_of_pieces_gone(KIND_OF[kind].place(), h.size);
    COUNT[3].fetch_add(1, Ordering::Relaxed);
    drop(h);
}

/// Once a second: releases each kind's spare heap that has stayed empty for
/// [`spare_secs`] (module comment, "Heaps go back").
pub(crate) fn second() {
    let secs = spare_secs();
    if secs == 0 {
        return;
    }
    let mut released = Vec::new();
    {
        let mut pools = pools();
        for (kind, pool) in pools.iter_mut().enumerate() {
            for i in 0..pool.heaps.len() {
                let old = pool.heaps[i]
                    .as_ref()
                    .is_some_and(|h| h.empty() && h.empty_since.is_some_and(|t| t.elapsed().as_secs() >= secs));
                if old && let Some(h) = pool.heaps[i].take() {
                    pool.less_free(h.size);
                    released.push((kind, h));
                }
            }
        }
    }
    for (kind, h) in released {
        release(kind, h);
    }
}

/// For the memory line (`crate::hostmem`, `LARP_MEM_LINE`): by kind with
/// heaps, how many and their size, their free bytes, the least they were
/// since the last line, the empty heaps, the largest free piece and the
/// count of free pieces. Starts the next span of the least free.
pub(crate) fn line() -> String {
    const NAMES: [&str; KINDS] = ["card", "upload", "read-back", "shared", "zeroed", "card, brief"];
    let mb = |b: u64| b >> 20;
    let mut pools = pools();
    let mut parts = Vec::new();
    for (kind, pool) in pools.iter_mut().enumerate() {
        let heaps: Vec<&Heap> = pool.heaps.iter().flatten().collect();
        if !heaps.is_empty() {
            let empty = heaps.iter().filter(|h| h.empty()).count();
            let largest = heaps.iter().flat_map(|h| h.free.values()).max().copied().unwrap_or(0);
            let holes: usize = heaps.iter().map(|h| h.free.len()).sum();
            let full = heaps.iter().filter(|h| h.free_bytes * 4 < h.size).count();
            parts.push(format!(
                "{} {} of {} MB, free {} (at least {} all the while), {empty} empty, {full} over 3/4 taken, largest free \
                 piece {} KiB, {holes} free pieces",
                NAMES[kind],
                heaps.len(),
                mb(heap_size(KIND_OF[kind])),
                mb(pool.free),
                mb(pool.low),
                largest >> 10,
            ));
        }
        pool.low = pool.free;
    }
    parts.join("; ")
}

const KIND_OF: [Kind; KINDS] = [Kind::Card, Kind::Upload, Kind::ReadBack, Kind::Shared, Kind::Zeroed, Kind::Brief];

/// The piece a placed buffer lies in, given back when the host destroys the
/// buffer: private data of the buffer, a minimal COM object (its first
/// field the table of `IUnknown`'s three methods). Its bytes are counted in
/// `pool` (`crate::hostmem`) while it is taken.
#[repr(C)]
struct Piece {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: crate::hostmem::Pool,
    kind: Kind,
    heap: usize,
    at: u64,
    len: u64,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Piece::query, add_ref: Piece::add_ref, release: Piece::release };

/// The key of a [`Piece`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x8f3a_2c51_6d0b_4e7a_9c14_5b2e_71d8_a6f3);

impl Piece {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Piece`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Piece::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        unsafe { &*this.cast::<Piece>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        let left = unsafe { &*this.cast::<Piece>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let piece = unsafe { Box::from_raw(this.cast::<Piece>()) };
            crate::hostmem::piece_back(piece.pool, piece.kind.place(), piece.len);
            give(piece.kind as usize, piece.heap, piece.at, piece.len);
        }
        left
    }
}

/// A buffer of `size` bytes of `kind` for `pool`, placed in a heap of ours,
/// starting in `state` with `flags`; `None` where it is too large for one
/// or no heap can be made (the caller makes a committed one, as before).
/// Its bytes are not zeroed.
#[track_caller]
pub(crate) fn buffer(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let len = size.max(1).next_multiple_of(STEP);
    if len > MOST {
        return None;
    }
    let kind = kind.heaps();
    let (heap, number, at) = take(device, kind, len)?;
    place_in(device, kind, pool, size, len, heap, number, at, state, flags)
}

/// Places a buffer of `size` in the piece `at`, `len` long, of heap `number`
/// of `kind`, with its [`Piece`]; the piece is given back where it cannot be.
#[allow(clippy::too_many_arguments)]
fn place_in(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    len: u64,
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a heap of ours and a piece of it nothing else lies in.
    let placed = unsafe { device.CreatePlacedResource(&heap, at, &desc, state, None, &mut made) };
    let Some(buffer) = placed.as_ref().ok().and(made) else {
        give(kind as usize, number, at, len);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = ?placed.err(),
                size,
                kind = kind as usize,
                "a buffer could not be placed in a heap of ours: committed instead (said once)"
            );
        });
        return None;
    };
    let piece = Box::into_raw(Box::new(Piece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        kind,
        heap: number,
        at,
        len,
    }));
    // SAFETY: a COM object of ours, its first field its method table; the
    // `IUnknown` made here owns the reference it was made with.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: a plain call on a live buffer; the host takes a reference of
    // its own, and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // The piece is given back when `unknown` goes, right here: keep it
        // out of the heap instead, so that nothing else is placed in it
        // while this buffer lives.
        std::mem::forget(unknown);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    // Counted while taken; a lost piece stays counted, as it stays taken.
    crate::hostmem::piece(pool, kind.place(), len);
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// The sizes [`zeroed_buffer`] takes: on an RX 7700 XT the driver gives a
/// committed buffer of over 60 and up to 256 KiB 256 KiB of the card's
/// memory, and one up to 512 KiB 512 (`crate::vramtrace`'s test); placed,
/// it takes its size on 64 KiB. Larger ones cost their size committed.
const ZEROED_MOST: u64 = 512 << 10;

/// A buffer of `size` bytes in the card's memory for `pool`, unordered
/// access, starting in the common state and zeroed as a committed one is:
/// placed in a [`Kind::Zeroed`] heap, its piece cleared through the heap's
/// mapping before it is placed. `None` outside [`ZEROED_MOST`], where the
/// host has no GPU upload heaps or none can be made (the caller makes a
/// committed one). Its piece was a buffer's that the host destroyed, so no
/// submission uses it; a later one sees the cleared bytes
/// (`ExecuteCommandLists` orders what the CPU wrote before it).
#[track_caller]
pub(crate) fn zeroed_buffer(device: &ID3D12Device, pool: crate::hostmem::Pool, size: u64) -> Option<ID3D12Resource> {
    let len = size.max(1).next_multiple_of(STEP);
    if len > ZEROED_MOST || !zeroed_on(device) {
        return None;
    }
    let (heap, number, at, data) = take_mapped(device, Kind::Zeroed, len)?;
    let Some(data) = data else {
        give(Kind::Zeroed as usize, number, at, len);
        return None;
    };
    // SAFETY: the piece's bytes in the heap's mapping, ours alone now.
    unsafe { std::ptr::write_bytes(data, 0, len as usize) };
    // The write-combined stores done before the buffer is handed out.
    std::sync::atomic::fence(Ordering::SeqCst);
    place_in(device, Kind::Zeroed, pool, size, len, heap, number, at, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
}

/// Whether [`zeroed_buffer`] places: the host has GPU upload heaps, and
/// `LARP_ZEROED_HEAPS` is not `0`.
fn zeroed_on(device: &ID3D12Device) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var("LARP_ZEROED_HEAPS").is_ok_and(|v| v.trim() == "0") {
            return false;
        }
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: a plain query into a struct of its size.
        let asked = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut options).cast(), size_of_val(&options) as u32)
        };
        let on = asked.is_ok() && options.GPUUploadHeapSupported.as_bool();
        tracing::info!(on, "zeroed placed buffers (LARP_ZEROED_HEAPS): buffers of 64 to 512 KiB that start zeroed are placed in GPU upload heaps");
        on
    })
}

/// A piece of a heap of ours with no buffer placed in it: memory that tiles of a reserved
/// resource are mapped to (`crate::sparse`). Counted in its pool (`crate::hostmem`) while it is
/// held, and given back when it is dropped: its holder drops it only once no tile is mapped to
/// it and no submission that may use it is running, so a piece is never another buffer's while
/// the card may reach it through a mapping.
/// A piece that was one buffer's is another's only in a later submission: D3D12 needs no
/// aliasing barrier there ("the synchronization definition of ExecuteCommandLists is equivalent
/// to an aliasing barrier", `CreatePlacedResource`), and a buffer needs no initialization.
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    kind: Kind,
    pool: crate::hostmem::Pool,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on 64 KiB, a tile's size).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        put_back(self.kind as usize, self.number, self.at, self.len);
    }
}

/// A piece of `len` bytes (whole 64 KiB tiles, at most the largest piece a buffer is cut from)
/// of a heap of `kind` for `pool`, with no buffer in it; `None` where it is larger or no heap
/// has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(STEP) || len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    crate::hostmem::piece(pool, kind.place(), len);
    Some(Tiles { heap, number, at, len, kind, pool })
}

/// For the line of `crate::made`: buffers placed and given back since the
/// start, pieces lost, heaps held, heaps released since the start.
pub(crate) fn counts() -> [u64; 5] {
    let heaps = pools().iter().map(|p| p.heaps.iter().flatten().count() as u64).sum();
    [
        COUNT[0].load(Ordering::Relaxed),
        COUNT[1].load(Ordering::Relaxed),
        COUNT[2].load(Ordering::Relaxed),
        heaps,
        COUNT[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_heap_kind_holds_the_largest_placed_piece() {
        for kind in [Kind::Card, Kind::Upload, Kind::ReadBack, Kind::Shared, Kind::Brief] {
            assert!(heap_size(kind) >= MOST, "kind {}", kind as usize);
            assert_eq!(heap_size(kind) % STEP, 0, "kind {}", kind as usize);
        }
        assert!(heap_size(Kind::Zeroed) >= ZEROED_MOST);
        assert_eq!(heap_size(Kind::Card), HEAP);
        assert_eq!(heap_size(Kind::Upload), HEAP);
        assert_eq!(heap_size(Kind::Brief), HEAP);
        assert_eq!(heap_size(Kind::ReadBack), MOST);
        assert_eq!(heap_size(Kind::Shared), MOST);
    }

    #[test]
    fn heaps_refuse_pieces_larger_than_their_capacity() {
        for kind in [Kind::ReadBack, Kind::Shared] {
            assert!(kind.holds(MOST));
            assert!(!kind.holds(MOST + STEP), "kind {}", kind as usize);
        }
        for kind in [Kind::Card, Kind::Upload, Kind::Brief] {
            assert!(kind.holds(MOST + STEP));
            assert!(kind.holds(HEAP));
            assert!(!kind.holds(HEAP + STEP), "kind {}", kind as usize);
        }
    }

    #[test]
    fn empty_and_partly_used_heaps_account_their_live_bytes() {
        assert!(all_free(MOST, MOST));
        assert_eq!(live(MOST, MOST), 0);
        assert!(!all_free(MOST, MOST - STEP));
        assert_eq!(live(MOST, MOST - STEP), STEP);
        assert!(!all_free(HEAP, 0));
        assert_eq!(live(HEAP, 0), HEAP);
    }

    #[test]
    fn occupancy_counts_present_heaps_only() {
        let empty = (MOST, MOST);
        let partial = (HEAP, HEAP - STEP);
        assert_eq!(occupancy_of([Some(empty), None]), (0, MOST));
        assert_eq!(occupancy_of([Some(empty), Some(partial), None]), (STEP, MOST + HEAP));
        assert_eq!(occupancy_of([None, None]), (0, 0));
    }
}
