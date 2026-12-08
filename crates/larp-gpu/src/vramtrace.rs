//! `LARP_VRAM_TRACE`: which of the layer's driver calls the card's memory
//! grows in, for the memory the account of `crate::hostmem` names as in no
//! pool (the runtime's and the driver's own).
//!
//! Each traced call ([`scope`]) reads the system's count of the process's use
//! of the card's own memory (`QueryVideoMemoryInfo`, local segment group)
//! before and after itself and adds the difference to its site. Traced calls
//! run one at a time while the switch is on (a lock), so that two threads'
//! creations do not count into each other; a traced call inside another on
//! the same thread counts into the outer one. What grows outside every traced
//! call (command lists recording into their allocators, the driver's own
//! work, the title's pages) is the difference between the whole change and
//! the sites' sum. Every 30 seconds [`second`] writes the sums since the
//! start at info level.
//!
//! Off (the default) a traced call costs one relaxed load of a set flag.

use std::cell::Cell;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Dxgi::*;

/// Where a traced call is.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Site {
    GraphicsPipeline,
    ComputePipeline,
    StreamPipeline,
    CommandAllocator,
    CommandList,
    DescriptorHeap,
    QueryHeap,
    Heap,
    Texture,
    Buffer,
    Reserved,
    TileMapping,
    SwapChain,
    Ffx,
    Streamed,
}

const SITES: usize = 15;
const NAMES: [&str; SITES] = [
    "graphics pipelines",
    "compute pipelines",
    "stream pipelines",
    "command allocators",
    "command lists",
    "descriptor heaps",
    "query heaps",
    "heaps",
    "textures",
    "buffers",
    "reserved buffers",
    "tile mappings",
    "swap chain",
    "FidelityFX contexts (made and destroyed)",
    "streamed textures (the allocator's heaps)",
];

static DELTA: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];
/// Of the traced calls the account counted bytes for right after
/// ([`counted`]): their growth less those bytes, and how many.
static OVER: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];
static PAIRED: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];
static CALLS: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];
static LOCK: Mutex<()> = Mutex::new(());

struct Adapter(IDXGIAdapter3);
// SAFETY: DXGI adapters are free-threaded; only `QueryVideoMemoryInfo` is called.
unsafe impl Send for Adapter {}
// SAFETY: as above.
unsafe impl Sync for Adapter {}
static ADAPTER: OnceLock<Adapter> = OnceLock::new();
/// When the adapter was given, and the use then: what [`second`] counts from.
static BASE: OnceLock<(Instant, u64)> = OnceLock::new();

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    /// The last traced call's site and growth on this thread, for [`counted`].
    static LAST: Cell<Option<(usize, i64)>> = const { Cell::new(None) };
}

/// The account (`crate::hostmem`) counted `bytes` for what this thread
/// made last: paired with the traced call that made it, the rest of its
/// growth is the driver's own for it.
pub(crate) fn counted(bytes: u64) {
    if !on() {
        return;
    }
    if let Some((site, delta)) = LAST.with(Cell::take) {
        OVER[site].fetch_add(delta - bytes as i64, Relaxed);
        PAIRED[site].fetch_add(1, Relaxed);
    }
}

/// Whether `LARP_VRAM_TRACE` is set.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_VRAM_TRACE").is_some())
}

/// The host device's adapter, given once it is made (before any traced call
/// of the host's own making).
pub(crate) fn set_adapter(adapter: Option<&IDXGIAdapter3>) {
    if let (true, Some(a)) = (on(), adapter) {
        let _ = ADAPTER.set(Adapter(a.clone()));
        if let Some(now) = usage() {
            let _ = BASE.set((Instant::now(), now));
        }
        tracing::info!("video memory trace (LARP_VRAM_TRACE): on; traced creations run one at a time");
    }
}

fn usage() -> Option<u64> {
    let adapter = &ADAPTER.get()?.0;
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: a plain query that fills our structure.
    unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }.ok()?;
    Some(info.CurrentUsage)
}

/// A traced call in progress: its growth is counted when it is dropped.
pub(crate) struct Scope {
    site: usize,
    start: u64,
    _lock: MutexGuard<'static, ()>,
}

/// Starts tracing a call at `site`; `None` while the switch is off, before
/// the adapter is known, or inside another traced call on this thread.
pub(crate) fn scope(site: Site) -> Option<Scope> {
    if !on() || INSIDE.with(Cell::get) {
        return None;
    }
    LAST.with(|l| l.set(None));
    ADAPTER.get()?;
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let start = usage()?;
    INSIDE.with(|i| i.set(true));
    Some(Scope { site: site as usize, start, _lock: lock })
}

impl Drop for Scope {
    fn drop(&mut self) {
        INSIDE.with(|i| i.set(false));
        if let Some(now) = usage() {
            let delta = now as i64 - self.start as i64;
            DELTA[self.site].fetch_add(delta, Relaxed);
            CALLS[self.site].fetch_add(1, Relaxed);
            LAST.with(|l| l.set(Some((self.site, delta))));
        }
    }
}

/// Once a second: every 30 seconds, the sites' sums since the adapter was given.
pub(crate) fn second() {
    if !on() {
        return;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(now) = usage() else { return };
    let Some(&(start, base)) = BASE.get() else { return };
    let secs = start.elapsed().as_secs();
    if secs < NEXT.load(Relaxed) {
        return;
    }
    NEXT.store(secs + 30, Relaxed);
    let mb = |b: i64| b as f64 / (1u64 << 20) as f64;
    let mut sites: Vec<(usize, i64)> = (0..SITES).map(|i| (i, DELTA[i].load(Relaxed))).collect();
    let traced: i64 = sites.iter().map(|s| s.1).sum();
    sites.sort_by_key(|s| -s.1.abs());
    let parts: Vec<String> = sites
        .iter()
        .filter(|s| CALLS[s.0].load(Relaxed) > 0)
        .map(|&(i, d)| format!("{} {:+.0} ({} calls)", NAMES[i], mb(d), CALLS[i].load(Relaxed)))
        .collect();
    let whole = now as i64 - base as i64;
    let over: Vec<String> = (0..SITES)
        .filter(|&i| PAIRED[i].load(Relaxed) > 0)
        .map(|i| format!("{} {:+.0} over {} made", NAMES[i], mb(OVER[i].load(Relaxed)), PAIRED[i].load(Relaxed)))
        .collect();
    tracing::info!(
        "video memory trace: the card's memory in use {:.0} MB, {:+.0} since the device was made {} s ago; in traced calls {:+.0}: {}; \
         outside them {:+.0}; beyond the bytes the account counted for them: {}",
        mb(now as i64),
        mb(whole),
        secs,
        mb(traced),
        if parts.is_empty() { "none".to_string() } else { parts.join(", ") },
        mb(whole - traced),
        if over.is_empty() { "none".to_string() } else { over.join(", ") }
    );
}

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::core::Interface;

    /// What the card's memory in use grows by for committed buffers of
    /// each size, per buffer (run by hand: `-- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn committed_buffer_rounding() {
        // SAFETY: plain DXGI and D3D12 calls on objects made here.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
            let adapter: IDXGIAdapter3 = factory.EnumAdapters1(0).expect("adapter").cast().expect("adapter3");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).expect("device");
            let device = device.expect("device");
            let usage = || {
                let mut i = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut i).expect("query");
                i.CurrentUsage as i64
            };
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            const N: i64 = 64;
            for kib in [4u64, 60, 64, 100, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 3072, 4096, 8192] {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: kib << 10,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                };
                let before = usage();
                let mut kept = Vec::new();
                for _ in 0..N {
                    let mut b: Option<ID3D12Resource> = None;
                    device
                        .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut b)
                        .expect("buffer");
                    kept.push(b);
                }
                let each = (usage() - before) / N;
                println!(
                    "committed {:>5} KiB: {:>6} KiB each on the card ({:+} KiB over its 64 KiB-rounded size)",
                    kib,
                    each >> 10,
                    (each >> 10) - (kib.next_multiple_of(64) as i64)
                );
                drop(kept);
            }
            let before = usage();
            let mut h: Option<ID3D12Heap> = None;
            device
                .CreateHeap(
                    &D3D12_HEAP_DESC {
                        SizeInBytes: 64 << 20,
                        Properties: heap,
                        Alignment: 0,
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                    },
                    &mut h,
                )
                .expect("heap");
            println!("heap of 64 MiB: {} KiB on the card", (usage() - before) >> 10);
        }
    }

    /// Buffers of 64 to 256 KiB placed in a GPU upload heap, unordered
    /// access, in the common state (as `crate::heaps::zeroed_buffer` makes
    /// them): made, and what they take beyond the heap.
    #[test]
    #[ignore]
    fn zeroed_heap_buffers() {
        // SAFETY: plain DXGI and D3D12 calls on objects made here.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
            let adapter: IDXGIAdapter3 = factory.EnumAdapters1(0).expect("adapter").cast().expect("adapter3");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).expect("device");
            let device = device.expect("device");
            let usage = || {
                let mut i = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut i).expect("query");
                i.CurrentUsage as i64
            };
            let props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
            let before = usage();
            let mut heap: Option<ID3D12Heap> = None;
            device
                .CreateHeap(&D3D12_HEAP_DESC { SizeInBytes: 64 << 20, Properties: props, Alignment: 0, Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS }, &mut heap)
                .expect("gpu upload heap");
            let heap = heap.expect("heap");
            let after_heap = usage();
            let desc = |w: u64, f| D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: w,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: f,
                ..Default::default()
            };
            let mut span: Option<ID3D12Resource> = None;
            device.CreatePlacedResource(&heap, 0, &desc(64 << 20, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut span).expect("span");
            let span = span.expect("span");
            let mut data = std::ptr::null_mut();
            span.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut data)).expect("map");
            std::ptr::write_bytes(data.cast::<u8>(), 0, 64 << 20);
            let mut kept = Vec::new();
            let mut at = 0u64;
            for kib in [64u64, 128, 192, 256].iter().cycle().take(200) {
                let len = kib << 10;
                let mut b: Option<ID3D12Resource> = None;
                device
                    .CreatePlacedResource(&heap, at, &desc(len, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COMMON, None, &mut b)
                    .expect("placed uav buffer in a gpu upload heap");
                kept.push(b);
                at += len;
            }
            println!(
                "gpu upload heap 64 MiB: {} KiB; 200 placed buffers ({} KiB of them) took {} KiB more",
                (after_heap - before) >> 10,
                at >> 10,
                (usage() - after_heap) >> 10
            );
        }
    }
}
