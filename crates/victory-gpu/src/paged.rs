//! CPU-visible tiled buffer backing for partially mapped title windows.
//!
//! Test 52 kept multi-MiB committed L0 buffers for windows containing holes.
//! Reserved GPU address space need not consume storage for those holes. This
//! uses ordinary WRITE_BACK/L0 heaps, never imported title heaps: WARP and
//! the RTX 4050 Laptop both passed NULL reads and aliased GPU writes on
//! 2026-12-02. Every valid title page remains backed, with unchanged offsets.

use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Foundation::E_INVALIDARG;

pub(crate) const TILE: usize = 64 << 10;
const ABSENT: u32 = u32::MAX;
static BYTES: AtomicU64 = AtomicU64::new(0);
static WINDOWS: AtomicU64 = AtomicU64::new(0);
static LOGICAL: AtomicU64 = AtomicU64::new(0);

pub(crate) fn live_bytes() -> u64 { BYTES.load(Ordering::Relaxed) }
pub(crate) fn any() -> bool { WINDOWS.load(Ordering::Relaxed) != 0 }
pub(crate) fn stats() -> [u64; 3] { [WINDOWS.load(Ordering::Relaxed), LOGICAL.load(Ordering::Relaxed), live_bytes()] }

/// The caller holds the title's mapping read guard until its Shadow is
/// registered for remap invalidation. Include ordinary committed memory as
/// well as soft physical views: a gap in the registry need not be a hole.
pub(crate) fn plan(start: usize, len: usize) -> Option<Vec<bool>> {
    use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT};
    if start % TILE != 0 || len == 0 || len % TILE != 0 { return None; }
    let end = start.checked_add(len)?;
    let mut backed = vec![false; len / TILE];
    let mut mark = |from: usize, to: usize| {
        let from = from.max(start);
        let to = to.min(end);
        if from < to {
            for page in (from - start) / TILE..(to - start).div_ceil(TILE) { backed[page] = true; }
        }
    };
    for (at, bytes) in crate::inplace::shown_runs(start, len) { mark(at, at.checked_add(bytes)?); }
    let mut at = start;
    while at < end {
        // SAFETY: read-only query of this process, with a correctly sized output.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { VirtualQuery(at as *const _, &mut info, std::mem::size_of_val(&info)) } == 0 { return None; }
        let stop = (info.BaseAddress as usize).checked_add(info.RegionSize)?;
        if stop <= at { return None; }
        if info.State == MEM_COMMIT { mark(at, stop); }
        at = stop;
    }
    let present = backed.iter().filter(|&&b| b).count();
    (present > 0 && present < backed.len()).then_some(backed)
}

struct Storage {
    // CPU mapping resource must be released before its placed heap.
    _mapped: ID3D12Resource,
    heap: ID3D12Heap,
    data: usize,
    bytes: u64,
}
// SAFETY: D3D12 objects are free-threaded; CPU accesses follow Shadow's
// existing merge locks and submission/fence ownership rules.
unsafe impl Send for Storage {}
// SAFETY: immutable mapping metadata; as above for access to the mapped bytes.
unsafe impl Sync for Storage {}
impl Drop for Storage {
    fn drop(&mut self) { BYTES.fetch_sub(self.bytes, Ordering::Relaxed); }
}

pub(crate) struct Paged {
    pub(crate) resource: ID3D12Resource,
    storage: Arc<Storage>,
    tiles: Box<[u32]>,
    len: usize,
}
// SAFETY: metadata is immutable after construction; Storage documents access.
unsafe impl Send for Paged {}
// SAFETY: as above.
unsafe impl Sync for Paged {}
impl Drop for Paged {
    fn drop(&mut self) {
        WINDOWS.fetch_sub(1, Ordering::Relaxed);
        LOGICAL.fetch_sub(self.len as u64, Ordering::Relaxed);
    }
}

fn desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1,
        DepthOrArraySize: 1, MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..Default::default()
    }
}

impl Paged {
    /// Queue mapping must precede publishing the resource to a recording list.
    /// The resource itself keeps Storage, even if only a descriptor holds it.
    pub(crate) fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue, backed: &[bool]) -> windows::core::Result<Self> {
        let len = backed.len().checked_mul(TILE).ok_or_else(|| windows::core::Error::from_hresult(E_INVALIDARG))?;
        let count = backed.iter().filter(|&&b| b).count();
        if count == 0 || count == backed.len() || backed.len() > u32::MAX as usize {
            return Err(windows::core::Error::from_hresult(E_INVALIDARG));
        }
        let bytes = count as u64 * TILE as u64;
        // SAFETY: ordinary, exclusively owned resources. All arrays below
        // remain live through UpdateTileMappings; no imported heap is used.
        unsafe {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut options).cast(), std::mem::size_of_val(&options) as u32)?;
            if options.TiledResourcesTier.0 < 2 {
                return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_NOTIMPL));
            }
            let properties = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM, CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0, ..Default::default()
            };
            let hd = D3D12_HEAP_DESC { SizeInBytes: bytes, Properties: properties,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::buffer_not_resident(), ..Default::default() };
            let mut heap: Option<ID3D12Heap> = None;
            device.CreateHeap(&hd, &mut heap)?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            crate::host::buffer_resident(device, &heap)?;
            crate::host::buffer_mapped(device)?;
            let mut mapped: Option<ID3D12Resource> = None;
            device.CreatePlacedResource(&heap, 0, &desc(bytes), D3D12_RESOURCE_STATE_COMMON, None, &mut mapped)?;
            let mapped = mapped.ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            mapped.Map(0, None, Some(&mut data))?;
            if data.is_null() { return Err(windows::core::Error::empty()); }
            std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
            BYTES.fetch_add(bytes, Ordering::Relaxed);
            let storage = Arc::new(Storage { _mapped: mapped, heap, data: data as usize, bytes });
            let mut resource: Option<ID3D12Resource> = None;
            device.CreateReservedResource(&desc(len as u64), D3D12_RESOURCE_STATE_COMMON, None, &mut resource)?;
            let resource = resource.ok_or_else(windows::core::Error::empty)?;
            crate::inplace::keep_owner(&resource, storage.clone())?;
            let mut tiles = Vec::with_capacity(backed.len());
            let (mut flags, mut starts, mut counts) = (Vec::new(), Vec::new(), Vec::<u32>::new());
            let mut next = 0u32;
            for &present in backed {
                let flag = if present { D3D12_TILE_RANGE_FLAG_NONE } else { D3D12_TILE_RANGE_FLAG_NULL };
                let index = if present { let index = next; next += 1; index } else { ABSENT };
                tiles.push(index);
                if flags.last() == Some(&flag) { *counts.last_mut().expect("range exists") += 1; }
                else { flags.push(flag); starts.push(if present { index } else { 0 }); counts.push(1); }
            }
            let coord = D3D12_TILED_RESOURCE_COORDINATE::default();
            let region = D3D12_TILE_REGION_SIZE { NumTiles: backed.len() as u32, UseBox: false.into(), ..Default::default() };
            queue.UpdateTileMappings(&resource, 1, Some(&coord), Some(&region), &storage.heap,
                flags.len() as u32, Some(flags.as_ptr()), Some(starts.as_ptr()), Some(counts.as_ptr()), D3D12_TILE_MAPPING_FLAG_NONE);
            WINDOWS.fetch_add(1, Ordering::Relaxed);
            LOGICAL.fetch_add(len as u64, Ordering::Relaxed);
            Ok(Self { resource, storage, tiles: tiles.into_boxed_slice(), len })
        }
    }

    pub(crate) fn physical_bytes(&self) -> u64 { self.storage.bytes }

    /// Valid only within one logical tile. None is a GPU NULL tile: reads
    /// return zeros, stores are discarded, and it has no writable CPU pointer.
    pub(crate) fn pointer(&self, offset: usize, bytes: usize) -> Option<*mut u8> {
        if offset >= self.len || bytes > TILE - offset % TILE { return None; }
        let index = *self.tiles.get(offset / TILE)?;
        (index != ABSENT).then(|| (self.storage.data + index as usize * TILE + offset % TILE) as *mut u8)
    }

    pub(crate) fn parts(&self, offset: usize, bytes: usize, mut f: impl FnMut(usize, Option<*mut u8>, usize)) {
        let end = offset.saturating_add(bytes).min(self.len);
        let mut at = offset;
        while at < end {
            let n = (TILE - at % TILE).min(end - at);
            f(at, self.pointer(at, n), n);
            at += n;
        }
    }

    /// # Safety
    /// Destination holds `bytes` writable bytes; caller owns the CPU access
    /// interval under Shadow's locks/fences. Destination need not be initialized.
    pub(crate) unsafe fn read(&self, offset: usize, destination: *mut u8, bytes: usize) {
        // SAFETY: destination contract; each tile writes a disjoint subrange.
        unsafe {
            std::ptr::write_bytes(destination, 0, bytes);
            self.parts(offset, bytes, |at, source, n| {
                if let Some(source) = source { std::ptr::copy_nonoverlapping(source, destination.add(at - offset), n); }
            });
        }
    }

    /// # Safety
    /// Source holds `bytes` readable bytes; caller owns the CPU access interval.
    pub(crate) unsafe fn write(&self, offset: usize, source: *const u8, bytes: usize) {
        // SAFETY: source contract; stores to GPU NULL tiles are discarded.
        unsafe {
            self.parts(offset, bytes, |at, destination, n| {
                if let Some(destination) = destination { std::ptr::copy_nonoverlapping(source.add(at - offset), destination, n); }
            });
        }
    }
}
