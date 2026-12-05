//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;

/// Bytes of a texture pool block (`VICTORY_TEXTURE_BLOCK_MB`, 4 to 64 MiB;
/// defaults to 16 MiB on small-RAM hosts so evicted textures empty and return
/// whole blocks instead of leaving gigabytes of free holes inside 64 MiB heaps).
fn texture_block_size() -> u64 {
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let default_mb = if crate::residency::small_host_ram() { 16 } else { 64 };
        let mb = std::env::var("VICTORY_TEXTURE_BLOCK_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default_mb)
            .clamp(4, 64);
        mb << 20
    })
}

/// Bytes of a block in the 4 KiB-aligned small-texture pool (`SMALL`).
fn small_block_size() -> u64 {
    texture_block_size().min(8 << 20)
}
const GROWTH_BACKOFF_MS: u64 = 500;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory. Keep
/// this cache to 128 MiB of host RAM while idle;
/// host-memory pressure reduces it further to one block or none.
const STAGING_KEPT: usize = 2;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
// CPU-visible pools must never inherit the texture/VRAM spare budget on
// their allocation path. Publish these even if a pool is busy during room().
static STAGING_SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static BUFFER_SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let host_low = crate::residency::host_room_low();
    let limit = if host_low { SPARE } else { spares(memory, crate::host::keep_freed() && !pressure) };
    let texture_limit = texture_spares(memory, limit, spare_scale().then(ahead));
    let texture_limit = if (pressure || host_low) && ahead() == 0 {
        texture_limit.min(1)
    } else {
        texture_limit
    };
    SPARES.store(texture_limit, Ordering::Relaxed);
    let critical = crate::residency::critical_commit();
    let (staging_limit, buffers_limit) = host_spares(limit, pressure, host_low, critical);
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    BUFFER_SPARES.store(buffers_limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    for textures in [&TEXTURES, &SMALL] {
        if let Ok(mut pool) = textures.try_lock() {
            pool.reclaim(tick, texture_limit, true);
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        pool.reclaim(tick, staging_limit, true);
    }
    for buffers in [&UPLOADS, &SHARED, &SHARED_SIX_MIB] {
        if let Ok(mut pool) = buffers.try_lock() {
            pool.reclaim(tick, buffers_limit, true);
        }
    }
    if stats_on() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        if ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            stats();
        }
    }
}

/// Caps empty texture blocks by the DXGI budget only with VICTORY_SPARE_SCALE=1.
fn spare_scale() -> bool {
    static SCALE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| std::env::var_os("VICTORY_SPARE_SCALE").is_some_and(|v| v == "1"))
}

fn texture_spares(memory: Option<[u64; 4]>, limit: usize, ripe_ahead: Option<usize>) -> usize {
    match (memory, ripe_ahead) {
        (Some([budget, ..]), Some(ripe_ahead)) => {
            // Ripe::now and Pool::rested share SPARES. Keep the ripe target and the
            // staging ceiling; the upload and shared buffer ceilings are lower still.
            let scaled = (budget / 32 / BLOCK)
                .max(ripe_ahead as u64)
                .max(STAGING_KEPT as u64)
                .min(SPARE_KEPT as u64);
            limit.min(scaled as usize)
        }
        _ => limit,
    }
}

/// The independent idle-block budgets for CPU-visible storage. No live
/// allocations or pieces still within REST are affected.
fn host_spares(texture_limit: usize, pressure: bool, host_low: bool, critical: bool) -> (usize, usize) {
    if critical {
        (0, 0)
    } else if pressure {
        (0, 1)
    } else if host_low {
        (1, 1)
    } else {
        (texture_limit.min(STAGING_KEPT), BUFFERS_KEPT)
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => spare_kept(),
        _ => SPARE,
    }
}

/// Empty blocks let go to Windows, and their bytes, since the start (both
/// pools: a texture block and a staging block are the PC's memory alike).
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed)]
}

/// [`SPARE_KEPT`], or `VICTORY_SPARE_BLOCKS` (from [`SPARE`] to it): the
/// empty blocks of textures kept while the card has room. They are the
/// card's memory, which the system counts against the PC's commit: 64 of
/// them are 4 GiB.
fn spare_kept() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        std::env::var("VICTORY_SPARE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(SPARE_KEPT, |n| n.clamp(SPARE, SPARE_KEPT))
    })
}

/// How many empty blocks of textures are kept now, for the log.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn spares_now() -> usize {
    SPARES.load(Ordering::Relaxed)
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

const DEFAULT_RIPE_BLOCKS: usize = 12;

/// Whether textures' uploads take their memory from the staging pool
/// (`VICTORY_STAGING_POOL`; default on, even with `VICTORY_TEXTURE_POOL=0`;
/// `0`: as the texture pool is). With the texture pool off it was off too, and
/// every upload made a committed upload buffer of its own in system memory and
/// waited for it to be resident: on a 16 GB PC 157,000-175,000 residency waits
/// (52 s) against 31,000 (25 s) in the same room, 34.6 s of making staging
/// buffers against 0.3 s, and 18,000-21,000 hard faults a second against 2,600
/// (runs t1, t2, t4, 2026-11-29). The staging pool's pieces are only buffers;
/// the aliasing of textures cut from blocks stays with [`on`].
pub(crate) fn staging_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_STAGING_POOL").as_deref() {
        Ok("0") => on(),
        _ => true,
    })
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| {
        std::env::var("VICTORY_RIPE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_RIPE_BLOCKS)
    })
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }

    fn has_room(&self, len: u64, align: u64) -> bool {
        let align = align.max(1);
        self.0.iter().any(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            at.saturating_add(len) <= start.saturating_add(size)
        })
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    size: u64,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    /// Bytes of its pieces taken and not free again (resting ones count).
    held: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Bytes in the free ranges of retained blocks.
    free_bytes: u64,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    budget: &'static AtomicUsize,
    retry_growth_at: u64,
    /// Blocks being made ahead by a thread outside the lock ([`take_from`]),
    /// counted as empty ones so that no two threads make the same one.
    making_ahead: usize,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Self::with_budget(most, &SPARES)
    }

    const fn with_budget(most: usize, budget: &'static AtomicUsize) -> Pool<B> {
        Pool { blocks: Vec::new(), free_bytes: 0, resting: VecDeque::new(), spare: 0, most, budget, retry_growth_at: 0, making_ahead: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    /// (`make` runs with the pool borrowed; the pools of the process are
    /// taken from with [`take_from`], which makes blocks with their lock let go.)
    #[cfg(test)]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[cfg(test)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_sized(len, align, now, ripe, || make().map(|memory| (memory, BLOCK)))
    }

    #[cfg(test)]
    fn take_sized(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<(B, u64)>,
    ) -> Option<(Piece, B, bool)> {
        let (i, start) = match self.cut(len, align, now, ripe, BLOCK)? {
            Some(found) => found,
            None => {
                if !self.may_grow(now) {
                    return None;
                }
                let Some((memory, size)) = make() else {
                    self.failed_growth(now);
                    return None;
                };
                self.add_and_cut(memory, size, ripe.started, len, align)?
            }
        };
        if self.short_ahead(now, ripe) {
            match make() {
                Some((memory, size)) => {
                    self.add(memory, size, ripe.started);
                }
                None => self.failed_growth(now),
            }
        }
        self.taken(i, start, len, ripe)
    }

    /// Where a piece of `len` bytes was cut from a block there is: `None`
    /// if it is never pooled, `Some(None)` if no block has room.
    fn cut(&mut self, len: u64, align: u64, now: u64, ripe: Ripe, block_size: u64) -> Option<Option<(usize, u64)>> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { block_size } else { block_size / 2 } {
            return None;
        }
        self.rested(now);
        let found = self.block_with_room(len, align, ripe, fullest_first())
            .and_then(|i| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        if found.is_some() {
            self.free_bytes -= len;
        }
        Some(found)
    }

    /// Select without allocating or sorting under the pool lock. Equal held
    /// counts keep the lowest index, as the previous stable sort did. Track
    /// the oldest fallback in the same pass, without changing any free range
    /// until the winning block is known.
    fn block_with_room(&self, len: u64, align: u64, ripe: Ripe, fullest: bool) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        let mut oldest: Option<(u64, usize)> = None;
        for (i, block) in self.blocks.iter().enumerate() {
            let Some(block) = block else { continue };
            let ready = ripe.is(block);
            let better = ready && best.is_none_or(|(_, held)| block.held > held);
            let fallback = ripe.ahead > 0 && best.is_none()
                && oldest.is_none_or(|key| (block.made, i) < key);
            if !(better || fallback) || !block.free.has_room(len, align) {
                continue;
            }
            if better {
                if !fullest { return Some(i) }
                best = Some((i, block.held));
            }
            if fallback { oldest = Some((block.made, i)); }
        }
        best.map(|(i, _)| i).or_else(|| oldest.map(|(_, i)| i))
    }

    /// Whether [`Pool::cut`] can place `(len, align)` into an existing block
    /// without allocating a new block.
    fn can_place_without_growth(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> bool {
        let align = align.max(1);
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return false;
        }
        self.rested(now);
        self.blocks.iter().flatten().any(|b| b.free.has_room(len, align))
    }

    /// Whether a block may be made now: a failed 64 MiB block must not
    /// trigger another driver call for each small texture. Existing free
    /// ranges remain usable during backoff.
    fn may_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn failed_growth(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(GROWTH_BACKOFF_MS);
    }

    /// Adds a block just made and cuts the piece from it.
    fn add_and_cut(&mut self, memory: B, size: u64, made: u64, len: u64, align: u64) -> Option<(usize, u64)> {
        let i = self.add(memory, size, made);
        let start = self.blocks[i].as_mut()?.free.take(len, align)?;
        self.free_bytes -= len;
        Some((i, start))
    }

    /// Whether a block is to be made ahead: fewer are empty (or being made)
    /// than are wanted.
    fn short_ahead(&self, now: u64, ripe: Ripe) -> bool {
        ripe.ahead > 0
            && self.may_grow(now)
            && self.blocks.iter().flatten().filter(|b| b.free.whole(b.size)).count() + self.making_ahead < ripe.ahead
    }

    /// The piece cut at `start` of block `i`, its memory, and whether it was
    /// used before.
    fn taken(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let block = self.blocks[i].as_mut()?;
        if ripe.ahead > 0 && !ripe.is(block) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        block.held += len;
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn add(&mut self, memory: B, size: u64, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(size), size, used_to: 0, made, since: crate::host::now_ms(), held: 0 });
        self.free_bytes += size;
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// The resource's final COM reference is gone AND the host submission
    /// retirement boundary has completed. No additional wall-clock rest is
    /// required for CPU buffers, which have no texture compression metadata.
    fn give_completed(&mut self, piece: Piece, now: u64) {
        // Older, timed returns may still be resting (e.g. failed creations).
        // Process this proven-complete piece immediately, not behind them.
        self.resting.push_front((now, piece));
        self.rested(now);
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, self.budget.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                self.free_bytes += piece.len;
                block.held = block.held.saturating_sub(piece.len);
                any |= block.free.whole(block.size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if let Some(empty) = block.as_ref().filter(|b| b.free.whole(b.size)) {
                    spare += 1;
                    if spare > most {
                        self.free_bytes -= empty.size;
                        LET_GO[0].fetch_add(1, Ordering::Relaxed);
                        LET_GO[1].fetch_add(empty.size, Ordering::Relaxed);
                        *block = None;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    #[cfg(any(test, feature = "diagnostics"))]
    fn bytes(&self) -> u64 {
        self.blocks.iter().flatten().map(|block| block.size).sum()
    }

    /// What the blocks hold now, for [`stats`].
    fn census(&self) -> Census {
        let mut c = Census::default();
        for block in self.blocks.iter().flatten() {
            c.blocks += 1;
            c.bytes += block.size;
            c.empty += u64::from(block.free.whole(block.size));
            let mut free = 0;
            for &len in block.free.0.values() {
                free += len;
                c.ranges += 1;
                c.largest = c.largest.max(len);
                if len >= 1 << 20 {
                    c.wide += len;
                }
            }
            c.free += free;
            // (Pieces that rest count as taken: they are not free yet.)
            c.full[((block.size - free) * 4 / block.size).min(3) as usize] += 1;
        }
        c.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        c
    }

    /// The blocks by how full they are: under a quarter, a quarter to a
    /// half, a half to three quarters, and more.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    fn fullness(&self) -> [u64; 4] {
        let mut n = [0u64; 4];
        for block in self.blocks.iter().flatten() {
            n[((block.held * 4 / block.size) as usize).min(3)] += 1;
        }
        n
    }
}

/// Whether a piece is cut from the fullest block that has room for it
/// (`VICTORY_POOL_FULLEST=0`: from the first one, as before). Cut from the
/// first one, new textures filled the holes old ones left in every block, so
/// that a block was seldom empty and let go: in run f-s1 the texture blocks
/// held 9.3 GB with 0.6 to 1.9 GB of them free. Cut from the fullest, the
/// sparse ones empty as their textures go and are let go
/// ([`Pool::reclaim`]).
fn fullest_first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_FULLEST").is_none_or(|v| v != "0"))
}

/// A pool's blocks at one moment: how many there are and how many of them
/// are empty; the bytes free in them now, in how many ranges, the largest of
/// those, and the bytes in ranges of 1 MiB and more; the bytes of pieces
/// given back that rest; and the blocks by how full they are, in quarters.
#[derive(Default)]
struct Census {
    blocks: u64,
    bytes: u64,
    empty: u64,
    free: u64,
    ranges: u64,
    largest: u64,
    wide: u64,
    resting: u64,
    full: [u64; 4],
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
/// Blocks of their own for the textures placed at multiples of 4 KiB
/// ([`small_placement`], [`small_apart`]).
static SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));

/// Whether the textures placed at multiples of 4 KiB are cut from blocks of
/// their own, never beside a texture of 64 KiB multiples
/// (`VICTORY_POOL_SMALL_APART=0`: from the same blocks, as before).
///
/// Run f-ps1 (`VICTORY_POOL_SMALL=1`, the same blocks): the house's walls
/// black from their first frame, every time, and no line in the log. A probe
/// on the card (RTX 4070 Ti SUPER) placed ten kinds of the title's small
/// textures side by side at 4 KiB, eight of a kind and one of each, and all
/// kept their own bytes: the card lays them out where they were placed. What is left is a small texture in the same 64 KiB of a
/// block as a texture of 64 KiB multiples (the card maps a block's memory
/// in pages of one size or the other); apart, none is.
fn small_apart() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL_APART").is_none_or(|v| v != "0"))
}

/// The pool a texture of `alignment` is cut from, and whether it is the
/// one of small textures.
fn pool_for(alignment: u64, apart: bool) -> (&'static Mutex<Pool<ID3D12Heap>>, bool) {
    let small = apart && alignment < 64 << 10;
    (if small { &SMALL } else { &TEXTURES }, small)
}
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::with_budget(STAGING_KEPT, &STAGING_SPARES));
static UPLOADS: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));
static SHARED: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));
static SHARED_SIX_MIB: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A growth callback can defer before making a driver allocation. Only
/// an allocation actually tried and refused starts the growth backoff.
enum BlockGrowth<B> {
    Deferred,
    Attempted(Option<(B, u64)>),
}

enum TakeOutcome<B> {
    Taken((Piece, B, bool)),
    Deferred,
    Unavailable,
}

thread_local! {
    static FIRST_UPLOAD_GROWTH: std::cell::Cell<crate::resource::FirstUploadGrowth> =
        const { std::cell::Cell::new(crate::resource::FirstUploadGrowth::Normal) };
}

pub(crate) struct FirstUploadGrowthGuard(crate::resource::FirstUploadGrowth);

impl Drop for FirstUploadGrowthGuard {
    fn drop(&mut self) {
        FIRST_UPLOAD_GROWTH.set(self.0);
    }
}

pub(crate) fn set_first_upload_growth(mode: crate::resource::FirstUploadGrowth) -> FirstUploadGrowthGuard {
    FirstUploadGrowthGuard(FIRST_UPLOAD_GROWTH.replace(mode))
}

pub(crate) fn current_first_upload_growth() -> crate::resource::FirstUploadGrowth {
    FIRST_UPLOAD_GROWTH.get()
}

/// [`Pool::take_ripe`] of a pool behind a lock, with blocks made while the
/// lock is let go. Making one is a 64 MiB heap or upload buffer, made
/// resident and waited for until it is mapped (`crate::host::resident`,
/// `crate::host::mapped`): a tenth of a millisecond to some, but over a
/// second near the card's budget (`MakeResident` waits for the system to
/// evict first). Under the lock every thread that took a texture, or gave
/// one back, waited for that.
///
/// `ripe` is asked again once a block is made: a block is ripe once the
/// submissions begun before it was made have finished, so its mark is
/// taken after the making (a mark taken before would be too low).
///
/// Two threads that both find no room may each make a block; the second
/// is a block made ahead, or a spare that [`Pool::reclaim`] lets go.
fn take_from<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    take_from_with_growth(pool, len, align, BLOCK, ripe, || BlockGrowth::Attempted(make().map(|memory| (memory, BLOCK))))
}

fn take_from_with_growth<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    block_size: u64,
    ripe: impl Fn() -> Ripe,
    make: impl FnMut() -> BlockGrowth<B>,
) -> Option<(Piece, B, bool)> {
    match take_from_detailed(pool, len, align, block_size, ripe, make) {
        TakeOutcome::Taken(taken) => Some(taken),
        TakeOutcome::Deferred | TakeOutcome::Unavailable => None,
    }
}

fn take_from_detailed<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    block_size: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> BlockGrowth<B>,
) -> TakeOutcome<B> {
    let first = ripe();
    let mut p = lock(pool);
    let Some(cut) = p.cut(len, align, now(), first, block_size) else {
        return TakeOutcome::Unavailable;
    };
    let (i, start) = match cut {
        Some(found) => found,
        None => {
            if current_first_upload_growth() == crate::resource::FirstUploadGrowth::ReuseOnly {
                return TakeOutcome::Deferred;
            }
            if !p.may_grow(now()) {
                return TakeOutcome::Unavailable;
            }
            drop(p);
            let made = make();
            let mark = ripe().started;
            p = lock(pool);
            let (memory, size) = match made {
                BlockGrowth::Deferred => return TakeOutcome::Deferred,
                BlockGrowth::Attempted(Some(memory)) => memory,
                BlockGrowth::Attempted(None) => {
                    p.failed_growth(now());
                    return TakeOutcome::Unavailable;
                }
            };
            let Some(found) = p.add_and_cut(memory, size, mark, len, align) else {
                return TakeOutcome::Unavailable;
            };
            found
        }
    };
    let ahead = p.short_ahead(now(), first);
    if ahead {
        p.making_ahead += 1;
    }
    let taken = p.taken(i, start, len, first);
    drop(p);
    if ahead {
        /// Counts the block as made (or not) even if `make` unwinds.
        struct Making<B: Clone + 'static>(&'static Mutex<Pool<B>>);
        impl<B: Clone + 'static> Drop for Making<B> {
            fn drop(&mut self) {
                let mut p = lock(self.0);
                p.making_ahead = p.making_ahead.saturating_sub(1);
            }
        }
        let making = Making(pool);
        let made = make();
        let mark = ripe().started;
        let mut p = lock(pool);
        // Counted off under the same lock the block is added under.
        std::mem::forget(making);
        p.making_ahead = p.making_ahead.saturating_sub(1);
        match made {
            BlockGrowth::Deferred => {}
            BlockGrowth::Attempted(Some((memory, size))) => {
                p.add(memory, size, mark);
            }
            BlockGrowth::Attempted(None) => p.failed_growth(now()),
        }
    }
    match taken {
        Some(taken) => TakeOutcome::Taken(taken),
        None => TakeOutcome::Unavailable,
    }
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Free bytes available for placement in existing texture blocks.
/// Returned pieces begin contributing when reclaim makes their ranges reusable.
pub(crate) fn texture_room() -> u64 {
    lock(&TEXTURES).free_bytes + lock(&SMALL).free_bytes
}

#[cfg(test)]
fn can_reuse_in_pools<B: Clone>(
    textures: &mut Pool<B>,
    small: &mut Pool<B>,
    len: u64,
    align: u64,
    apart: bool,
    now: u64,
    ripe: Ripe,
) -> bool {
    let align = align.max(1);
    let target = if apart && align < 64 << 10 { small } else { textures };
    target.can_place_without_growth(len, align, now, ripe)
}

/// Whether an existing range in the specific pool [`pool_for`] selects for
/// `align` can satisfy `(len, align)` without allocating a new block.
pub(crate) fn can_reuse_texture_range(len: u64, align: u64) -> bool {
    if !on() {
        return false;
    }
    let align = align.max(1);
    let (pool, _) = pool_for(align, small_apart());
    lock(pool).can_place_without_growth(len, align, now(), Ripe::now())
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 2] {
    let textures = lock(&TEXTURES).bytes() + lock(&SMALL).bytes();
    let staging = lock(&STAGING).bytes();
    [textures >> 20, staging >> 20]
}

/// Whether the texture blocks are counted in the log every five seconds
/// (`VICTORY_POOL_STATS=1`; off by default): how full the blocks are, how
/// their free bytes lie, the textures by the size of their pieces, and what
/// the small ones would hold at multiples of 4 KiB ([`small_placement`]),
/// which costs one more question of the host for each texture made.
///
/// What it showed on an RTX 4070 Laptop (8 GiB), Series S profile,
/// 2026-11-27, five minutes into a run with `VICTORY_POOL_SMALL=0`: 57
/// blocks (3,648 MB) for 2,387 MB of textures, 1,260 MB of them free in 1,655
/// ranges, 25 blocks less than half full and none empty; 13,363 of 15,836
/// textures in pieces of 64 KiB, and 13,748 that would hold 222 MB at
/// multiples of 4 KiB where they held 907 MB.
fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_STATS").is_some_and(|v| v == "1"))
}

/// The live textures by their piece's bytes (64 KiB and less, to 256 KiB, to
/// 1 MiB, to 4 MiB, more): how many, and the bytes.
static LIVE: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
/// The live textures that could lie at multiples of 4 KiB and do not: how
/// many, the bytes their pieces hold, and the bytes they would hold there.
static SMALLER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn class(len: u64) -> usize {
    match len {
        0..=0x1_0000 => 0,
        0x1_0001..=0x4_0000 => 1,
        0x4_0001..=0x10_0000 => 2,
        0x10_0001..=0x40_0000 => 3,
        _ => 4,
    }
}

/// A texture took `piece` (`made`) or gave it back; `small`: the bytes it
/// would hold at multiples of 4 KiB, 0 if it could not lie there or was not
/// asked ([`stats_on`]).
fn counted(piece: Piece, small: u64, made: bool) {
    let step = |counter: &AtomicU64, by: u64| {
        if made {
            counter.fetch_add(by, Ordering::Relaxed);
        } else {
            counter.fetch_sub(by, Ordering::Relaxed);
        }
    };
    let live = &LIVE[class(piece.len)];
    step(&live[0], 1);
    step(&live[1], piece.len);
    if small != 0 {
        step(&SMALLER[0], 1);
        step(&SMALLER[1], piece.len);
        step(&SMALLER[2], small);
    }
}

/// The log's line of [`stats_on`].
fn stats() {
    let c = lock(&TEXTURES).census();
    let live: [[u64; 2]; 5] = std::array::from_fn(|i| std::array::from_fn(|j| LIVE[i][j].load(Ordering::Relaxed)));
    let smaller: [u64; 3] = std::array::from_fn(|i| SMALLER[i].load(Ordering::Relaxed));
    let mb = |bytes: u64| bytes >> 20;
    let shared = lock(&SHARED_SIX_MIB).census();
    tracing::info!(
        heap_mb = mb(shared.bytes),
        free_mb = mb(shared.free),
        resting_mb = mb(shared.resting),
        reuses = SHARED_SIX_MIB_REUSES.load(Ordering::Relaxed),
        "six MiB shared buffer heap reuse"
    );
    tracing::info!(
        "texture blocks (VICTORY_POOL_STATS=1): {} of them ({} MB), {} MB held by {} textures, {} MB free now in {} ranges (the largest \
         {} KB; {} MB of it in ranges of 1 MiB and more), {} MB resting, {} blocks empty; blocks by how full: {} under a quarter, {} \
         under a half, {} under three quarters, {} above; textures by their piece: {} of 64 KiB ({} MB), {} to 256 KiB ({} MB), {} to \
         1 MiB ({} MB), {} to 4 MiB ({} MB), {} larger ({} MB); {} of them could lie at multiples of 4 KiB and would hold {} MB where \
         they hold {} MB",
        c.blocks,
        mb(c.bytes),
        mb(HELD.load(Ordering::Relaxed)),
        live.iter().map(|l| l[0]).sum::<u64>(),
        mb(c.free),
        c.ranges,
        c.largest >> 10,
        mb(c.wide),
        mb(c.resting),
        c.empty,
        c.full[0],
        c.full[1],
        c.full[2],
        c.full[3],
        live[0][0],
        mb(live[0][1]),
        live[1][0],
        mb(live[1][1]),
        live[2][0],
        mb(live[2][1]),
        live[3][0],
        mb(live[3][1]),
        live[4][0],
        mb(live[4][1]),
        smaller[0],
        mb(smaller[2]),
        mb(smaller[1]),
    );
}

/// For the memory line: texture blocks by how full they are ([`Pool::fullness`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn texture_fullness() -> [u64; 4] {
    lock(&TEXTURES).fullness()
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StagingGrowth {
    preferred: u64,
    retry_full_at: u64,
}

impl StagingGrowth {
    /// Reuse a successful smaller size during the pool's backoff interval.
    /// Below 16 MiB, try just the rounded request to bound driver calls.
    fn make<T>(
        &mut self,
        bytes: u64,
        now: u64,
        mut make: impl FnMut(u64) -> windows::core::Result<T>,
    ) -> Result<(T, u64), (u64, windows::core::Error)> {
        let minimum = bytes.next_multiple_of(64 << 10);
        let mut size = if now >= self.retry_full_at {
            BLOCK
        } else if self.preferred >= minimum {
            self.preferred
        } else {
            minimum.next_power_of_two()
        };
        let starting_size = size;
        loop {
            match make(size) {
                Ok(memory) => {
                    if size < starting_size {
                        self.preferred = size;
                        self.retry_full_at = now.saturating_add(GROWTH_BACKOFF_MS);
                    }
                    return Ok((memory, size));
                }
                Err(error) if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY && size > minimum => {
                    size = if size > (16 << 20) { (size / 2).max(minimum) } else { minimum };
                }
                Err(error) => return Err((size, error)),
            }
        }
    }
}

static STAGING_GROWTH: Mutex<StagingGrowth> = Mutex::new(StagingGrowth { preferred: BLOCK, retry_full_at: 0 });

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !staging_on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.checked_next_multiple_of(512)?;
    let (piece, memory, again) = take_from_with_growth(&STAGING, bytes, 512, BLOCK, || Ripe::ALL, || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return BlockGrowth::Deferred;
        }
        // Copy the growth preference so neither lock is held across D3D12 calls.
        let previous = *lock(&STAGING_GROWTH);
        let mut growth = previous;
        BlockGrowth::Attempted(match growth.make(bytes, now(), |size| host.try_upload_buffer_own(size)) {
            Ok(((buffer, data), size)) => {
                if growth != previous {
                    growth.retry_full_at = now().saturating_add(GROWTH_BACKOFF_MS);
                    *lock(&STAGING_GROWTH) = growth;
                }
                crate::host::name(&buffer, || "staging of textures (a block)".into());
                Some((Upload(buffer, data), size))
            }
            Err((size, error)) => {
                crate::host::Host::report_upload_error(size, &error);
                None
            }
        })
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    /// What [`counted`] was told of it.
    small: u64,
    /// The pool the piece goes back to.
    to: &'static Mutex<Pool<ID3D12Heap>>,
}

/// CPU heap pieces wait for the renderer's real fence/queued-submission
/// safety boundary instead of retaining dead storage for another 2500 ms.
/// This object owns a range, never the resource whose destructor created it.
struct CompletedCpuPiece<B: Clone + 'static> {
    to: &'static Mutex<Pool<B>>,
    piece: Piece,
}

impl<B: Clone + 'static> Drop for CompletedCpuPiece<B> {
    fn drop(&mut self) {
        lock(self.to).give_completed(self.piece, now());
    }
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            if std::ptr::eq(gone.to, &TEXTURES) || std::ptr::eq(gone.to, &SMALL) {
                HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                counted(gone.piece, gone.small, false);
            }
            if std::ptr::eq(gone.to, &UPLOADS) || std::ptr::eq(gone.to, &SHARED) || std::ptr::eq(gone.to, &SHARED_SIX_MIB) {
                crate::host::retire(CompletedCpuPiece { to: gone.to, piece: gone.piece });
            } else {
                lock(gone.to).give(gone.piece, now());
            }
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VICTORY_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// Ported from Belobug/VIctory-Belobug-AMD c278f0d, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that fork's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture). On an RTX 2060 (driver 621.14) the descriptor's base
/// moved with the offset and no further. The same build, Series S, the
/// switch alone: 13,259 textures of 64 KiB and less held 152 MB, 5,021 MB
/// in use against 5,839 MB with it off, the settled frame 12.5-13 fps
/// (77-80 ms, the card about 93 % busy) against about 10 fps and 100 ms.
/// No device loss. The texture queue was still just over its line (5,044
/// against 4,579). Logs victory-nvidia-play-20261128-202800 and
/// victory-nvidia-play-20261128-194556.
fn small_placement() -> bool {
    // `VICTORY_HOT_AB` file: new placements only (each piece keeps the alignment it was made with).
    if let Some(v) = crate::hot::over("VICTORY_POOL_SMALL") {
        return v != "0";
    }
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly. (Ported
/// from Belobug/VIctory-Belobug-AMD c278f0d.)
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only). Ported from
/// Belobug/VIctory-Belobug-AMD 4cd2d13.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// Belobug/VIctory-Belobug-AMD (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// The private data a resource cut from a block holds ([`Reclaim`]).
const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `resource` was cut from a block of this module's.
#[cfg(test)]
fn in_block(resource: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    // SAFETY: asks only the size of the private data, if there is any.
    unsafe { resource.GetPrivateData(&KEY, &mut size, None) }.is_ok() && size > 0
}

/// Whether `texture` was placed inside a pool block (so D3D12 aliasing
/// barriers are legal on it; committed fallback textures > `TEXTURE_BLOCK`
/// must not receive aliasing barriers or `Close()` fails with `E_INVALIDARG`).
pub(crate) fn is_pooled(texture: &ID3D12Resource) -> bool {
    if !on() {
        return false;
    }
    let mut size = 0u32;
    // SAFETY: querying presence with `None` writes only `size` and does not AddRef.
    unsafe { texture.GetPrivateData(&KEY, &mut size, None).is_ok() }
}

/// Makes `texture` (a texture or a buffer) give `piece` back to `to` when
/// the last reference to it goes.
fn give_back_to(texture: &ID3D12Resource, piece: Piece, small: u64, to: &'static Mutex<Pool<ID3D12Heap>>) {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, small, to }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

pub(crate) enum PoolTexture {
    Placed(ID3D12Resource),
    NotPooled,
    Deferred,
}

/// Resolves the D3D12 description and `(SizeInBytes, Alignment)` that
/// [`texture_for_upload`] will request on `device`.
///
/// # Safety
/// `desc` is a valid description.
unsafe fn resolve_texture_allocation(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
) -> Option<(D3D12_RESOURCE_DESC, D3D12_RESOURCE_ALLOCATION_INFO)> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    Some((d, info))
}

/// Exact D3D12 `(SizeInBytes, Alignment)` for placing `desc` in the texture pool.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture_placement_info(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
) -> Option<(u64, u64)> {
    // SAFETY: the caller guarantees `desc` points to a valid `D3D12_RESOURCE_DESC`.
    let (_, info) = unsafe { resolve_texture_allocation(device, desc) }?;
    Some((info.SizeInBytes, info.Alignment.max(1)))
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, deferred, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
#[cfg(test)]
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    // SAFETY: the caller guarantees `desc` points to a valid `D3D12_RESOURCE_DESC`.
    match unsafe { texture_for_upload(device, desc, state) } {
        PoolTexture::Placed(t) => Some(t),
        PoolTexture::NotPooled | PoolTexture::Deferred => None,
    }
}

/// As [`texture`], distinguishing dynamic-reserve deferral (`Deferred`) from
/// unpooled textures (`NotPooled`) so callers do not fall back to a committed
/// allocation when a concurrent upload took the reusable range.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture_for_upload(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> PoolTexture {
    let growth_mode = current_first_upload_growth();
    let unplaced = if growth_mode == crate::resource::FirstUploadGrowth::ReuseOnly {
        PoolTexture::Deferred
    } else {
        PoolTexture::NotPooled
    };
    // SAFETY: the caller guarantees `desc` points to a valid `D3D12_RESOURCE_DESC`.
    let Some((d, info)) = (unsafe { resolve_texture_allocation(device, desc) }) else {
        return unplaced;
    };
    // For the census ([`stats_on`]): what its piece would be at multiples of
    // 4 KiB, if it does not lie at those and the host would have it there.
    let small = if stats_on() && info.Alignment > u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) {
        // SAFETY: the caller's description.
        let mut at = unsafe { *desc };
        at.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
        // SAFETY: a plain query.
        let there = unsafe { device.GetResourceAllocationInfo(0, &[at]) };
        if there.SizeInBytes != u64::MAX && there.Alignment == at.Alignment { there.SizeInBytes } else { 0 }
    } else {
        0
    };
    let (pool, is_small) = pool_for(info.Alignment.max(1), small_apart());
    let block_size = if is_small { small_block_size() } else { texture_block_size() };
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = match take_from_detailed(pool, info.SizeInBytes, info.Alignment.max(1), block_size, Ripe::now, || {
        match growth_mode {
            crate::resource::FirstUploadGrowth::Normal => {}
            crate::resource::FirstUploadGrowth::ReuseOnly => return BlockGrowth::Deferred,
            crate::resource::FirstUploadGrowth::WithinReserve => {
                if !crate::resource::may_grow_texture_pool(block_size) {
                    return BlockGrowth::Deferred;
                }
            }
        }
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: block_size,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::fresh(1),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of texture memory");
        }
        if let Some(h) = &heap
            && let Err(e) = crate::host::resident_soon(device, h, true)
        {
            tracing::warn!(error = %e, "a block of texture memory is not resident");
            return BlockGrowth::Attempted(None);
        }
        BlockGrowth::Attempted(heap.map(|h| (h, block_size)))
    }) {
        TakeOutcome::Taken(taken) => taken,
        TakeOutcome::Deferred => return PoolTexture::Deferred,
        TakeOutcome::Unavailable => return unplaced,
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            counted(piece, small, true);
            give_back_to(&made, piece, small, pool);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, block_size);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            PoolTexture::Placed(made)
        }
        _ => {
            lock(pool).give(piece, now());
            unplaced
        }
    }
}

/// Whether upload buffers and shared buffers (the PC's memory, which the
/// CPU maps) of up to [`BUFFER_MOST`] are cut from blocks
/// (`VICTORY_BUFFER_POOL=0`: each an allocation of its own, as before).
///
/// Each was a committed resource made resident on the thread that asked
/// for it, about a millisecond each and up to 22 ms while the system pages.
/// A play log of 2026-11-28 02:20
/// counted in each 5 seconds of play 300 to 441 upload buffers made (355 to
/// 693 ms of waiting) and 220 to 382 shared buffers (180 to 790 ms), on the
/// threads that translate and submit the title's lists; the card's own
/// buffers were 44 to 51 (about 30 ms). Cut from a block, a buffer is one
/// placement and one mapping; the block's residency is waited for once per
/// 64 MiB.
///
/// A piece used before is zeroed by the CPU before it is handed out: a
/// committed buffer starts as zeros, and callers count on that (the host
/// copies of title buffers are compared against their card side, which
/// began as zeros). The card's own buffers are not pooled: no CPU can zero
/// them.
pub(crate) fn buffers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // Off on a small host by default: the pool's 64 MiB L0 blocks sit
        // there until they are empty whole (a single cached piece pins one),
        // and with under 24 GiB of RAM the L0 caches of ours add up past
        // the 8 GiB Windows gives the card (issue #1520). A switch decides
        // as before.
        std::env::var_os("VICTORY_BUFFER_POOL").map_or_else(|| !crate::residency::small_host_ram(), |v| v != "0")
    })
}

/// The largest buffer [`cpu_buffer`] cuts from a block; larger ones are
/// allocations of their own.
const BUFFER_MOST: u64 = 4 << 20;

/// Empty blocks of buffers kept ([`room`]): they are the PC's memory, and
/// commit charge (a log of 2026-11-28 had 674 MB of it left).
const BUFFERS_KEPT: usize = 2;

/// The piece a buffer of `size` bytes takes in a block: buffers lie at
/// multiples of 64 KiB. `None`: larger than [`BUFFER_MOST`], not cut from
/// a block.
fn buffer_piece(size: u64) -> Option<u64> {
    (size <= BUFFER_MOST).then(|| size.max(1).next_multiple_of(u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT)))
}

/// Where a buffer of [`cpu_buffer`] lies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CpuBuffer {
    /// An upload buffer (`crate::host::Host::upload_buffer`): the card
    /// reads it, the CPU writes it (write-combined).
    Upload,
    /// A shared buffer (`crate::host::Host::shared_buffer_now`): the PC's
    /// memory, cached, which shaders may read and write.
    Shared,
}

// Test 55 repeatedly failed committed shared allocations of exactly 6 MiB.
// Keep those in exact-size heaps, rather than wasting most of a 64 MiB block.
// Their ranges return only through the same completed-submission path as the
// smaller CPU buffers; room() releases empty heaps under memory pressure.
const SHARED_SIX_MIB_BYTES: u64 = 6 << 20;
static SHARED_SIX_MIB_REUSES: AtomicU64 = AtomicU64::new(0);

fn cpu_buffer_geometry(kind: CpuBuffer, size: u64) -> Option<(u64, u64)> {
    if kind == CpuBuffer::Shared && size == SHARED_SIX_MIB_BYTES {
        Some((size, size))
    } else {
        buffer_piece(size).map(|len| (len, BLOCK))
    }
}

/// Buffers cut from blocks since the start, by kind (upload, shared).
pub(crate) static CUT_BUFFERS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A buffer of `size` bytes in a block of `kind`, mapped, all zeros: what
/// `Host::upload_buffer` or `Host::shared_buffer_now` would have made.
/// `None`: not pooled (switched off, or outside [`cpu_buffer_geometry`]) or the
/// host refused; the caller makes an allocation of its own then.
pub(crate) fn cpu_buffer(device: &ID3D12Device, kind: CpuBuffer, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if crate::host::device_is_lost() { return None; }
    if !buffers_on() {
        return None;
    }
    const ALIGN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
    let (len, block_size) = cpu_buffer_geometry(kind, size)?;
    let pool = match (kind, block_size) {
        (CpuBuffer::Shared, SHARED_SIX_MIB_BYTES) => &SHARED_SIX_MIB,
        (CpuBuffer::Upload, _) => &UPLOADS,
        (CpuBuffer::Shared, _) => &SHARED,
    };
    let make = || {
        let properties = match kind {
            CpuBuffer::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            CpuBuffer::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: block_size,
            Properties: properties,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::buffer_not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, ?kind, "no block of buffers");
            return None;
        }
        let heap = heap?;
        let waited = crate::host::buffer_resident(device, &heap).and_then(|()| match kind {
            CpuBuffer::Upload => Ok(()),
            CpuBuffer::Shared => crate::host::buffer_mapped(device),
        });
        if let Err(e) = waited {
            tracing::warn!(error = %e, ?kind, "a block of buffers is not resident");
            return None;
        }
        Some(heap)
    };
    let (piece, heap, again) = take_from_with_growth(pool, len, ALIGN, block_size, || Ripe::ALL, || {
        BlockGrowth::Attempted(make().map(|heap| (heap, block_size)))
    })?;
    let (flags, state) = match kind {
        CpuBuffer::Upload => (D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ),
        CpuBuffer::Shared => (D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let placed = unsafe { device.CreatePlacedResource(&heap, piece.start, &desc, state, None, &mut made) };
    if let Err(error) = &placed {
        crate::host::note_device_error(error, "placing pooled CPU buffer");
    }
    let Some(made) = placed.ok().and(made) else {
        lock(pool).give(piece, now());
        return None;
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the whole of a CPU-visible buffer.
    let mapped = unsafe { made.Map(0, None, Some(&mut data)) };
    if let Err(error) = &mapped {
        crate::host::note_device_error(error, "mapping pooled CPU buffer");
    }
    if mapped.is_err() || data.is_null() {
        lock(pool).give(piece, now());
        return None;
    }
    if again {
        // SAFETY: the mapping holds `size` bytes, ours alone.
        unsafe { std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize) };
    }
    give_back_to(&made, piece, 0, pool);
    if block_size == SHARED_SIX_MIB_BYTES && again {
        SHARED_SIX_MIB_REUSES.fetch_add(1, Ordering::Relaxed);
    }
    CUT_BUFFERS[kind as usize].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::book::made(&made, || match kind {
        CpuBuffer::Upload => "an upload buffer in a block".into(),
        CpuBuffer::Shared => "a shared buffer in a block".into(),
    });
    Some((made, data.cast()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Kept only as a reference for placement equivalence and same-binary A/B
    // measurements. This is the allocation path before block_with_room.
    fn legacy_cut(pool: &mut Pool<u64>, len: u64, align: u64, ripe: Ripe, fullest: bool) -> Option<(usize, u64)> {
        pool.rested(0);
        let mut order: Vec<_> = (0..pool.blocks.len()).collect();
        if fullest {
            order.sort_by_key(|&i| std::cmp::Reverse(pool.blocks[i].as_ref().map_or(0, |b| b.held)));
        }
        let mut found = order.into_iter().find_map(|i| {
            let block = pool.blocks[i].as_mut()?;
            ripe.is(block).then_some(())?;
            Some((i, block.free.take(len, align)?))
        });
        if found.is_none() && ripe.ahead > 0 {
            let mut order: Vec<_> = pool.blocks.iter().enumerate()
                .filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            order.sort_unstable();
            found = order.into_iter().find_map(|(_, i)| Some((i, pool.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        if found.is_some() { pool.free_bytes -= len; }
        found
    }

    #[test]
    fn block_selection_matches_sorted_reference_with_holes_fragmentation_and_unripe_blocks() {
        static BUDGET: AtomicUsize = AtomicUsize::new(64);
        let mut seed = 71u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..256 {
            let mut source = Pool::with_budget(64, &BUDGET);
            for i in 0..32 {
                let id = source.add(i, BLOCK, next() % 8);
                if next() % 7 == 0 { source.blocks[id] = None; continue; }
                let block = source.blocks[id].as_mut().unwrap();
                block.free = Ranges(BTreeMap::new());
                for range in 0..16 {
                    if next() % 3 != 0 { block.free.0.insert(range * 4096 + next() % 128, 1 + next() % 2048); }
                }
                // Include ties independently of free size, as resting pieces do.
                block.held = next() % 8 * 4096;
            }
            for fullest in [false, true] {
                for ripe in [Ripe::ALL, Ripe { started: 8, finished: 3, ahead: 1 }, Ripe { started: 8, finished: 0, ahead: 1 }] {
                    let copy = || {
                        let mut p = Pool::with_budget(64, &BUDGET);
                        for block in &source.blocks {
                            p.blocks.push(block.as_ref().map(|b| Block {
                                memory: b.memory, free: Ranges(b.free.0.clone()), size: b.size,
                                used_to: b.used_to, made: b.made, since: b.since, held: b.held,
                            }));
                        }
                        p.free_bytes = p.blocks.iter().flatten().flat_map(|b| b.free.0.values()).sum();
                        p
                    };
                    let (mut old, mut new) = (copy(), copy());
                    for _ in 0..20 {
                        let len = 1 + next() % 3072;
                        let align = 1 << (next() % 11);
                        let expected = legacy_cut(&mut old, len, align, ripe, fullest);
                        new.rested(0);
                        let actual = new.block_with_room(len, align, ripe, fullest)
                            .and_then(|i| Some((i, new.blocks[i].as_mut()?.free.take(len, align)?)));
                        if actual.is_some() { new.free_bytes -= len; }
                        assert_eq!(actual, expected);
                        assert_eq!(new.free_bytes, old.free_bytes);
                        for (a, b) in new.blocks.iter().zip(&old.blocks) {
                            assert_eq!(a.as_ref().map(|b| &b.free.0), b.as_ref().map(|b| &b.free.0));
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "same-binary CPU allocator A/B; no GPU or title"]
    fn pool_selection_workload_matrix() {
        static BUDGET: AtomicUsize = AtomicUsize::new(2);
        const PAGE: u64 = 64 << 10;
        for count in [8usize, 64, 512] {
            for shape in ["one-hole", "many-fit", "fragmented", "unripe"] {
                let mut pool = Pool::with_budget(2, &BUDGET);
                for i in 0..count {
                    pool.add(i as u64, BLOCK, if shape == "unripe" { 1 + i as u64 } else { 0 });
                    let block = pool.blocks[i].as_mut().unwrap();
                    block.free = Ranges(BTreeMap::new());
                    if shape == "many-fit" || shape == "unripe" {
                        block.free.0.insert(0, (2 + (i * 37) % 128) as u64 * PAGE);
                    } else if shape == "fragmented" {
                        for j in 0..16 { block.free.0.insert(j * 4 * PAGE, if i % 8 == 0 && j == 15 { 2 * PAGE } else { PAGE }); }
                    } else if i == 0 { block.free.0.insert(0, 2 * PAGE); }
                    block.held = BLOCK - block.free.0.values().sum::<u64>();
                }
                pool.free_bytes = pool.blocks.iter().flatten().flat_map(|b| b.free.0.values()).sum();
                let ripe = if shape == "unripe" { Ripe { started: count as u64, finished: 0, ahead: 1 } } else { Ripe::ALL };
                let mut samples = [Vec::new(), Vec::new()];
                for round in 0..10 {
                    for mode in [round % 2, 1 - round % 2] {
                        let began = std::time::Instant::now();
                        for _ in 0..10_000 {
                            let result = if mode == 0 { legacy_cut(&mut pool, 2 * PAGE, PAGE, ripe, true) }
                                else { pool.cut(2 * PAGE, PAGE, 0, ripe, BLOCK).unwrap() };
                            let (i, at) = std::hint::black_box(result).unwrap();
                            pool.blocks[i].as_mut().unwrap().free.give(at, 2 * PAGE);
                            pool.free_bytes += 2 * PAGE;
                        }
                        if round > 0 { samples[mode].push(began.elapsed().as_nanos() as f64 / 10_000.0); }
                    }
                }
                for times in &mut samples { times.sort_by(f64::total_cmp); }
                eprintln!("{shape}, {count} blocks: sorted {:.1} ns, scan {:.1} ns, {:.2}x", samples[0][4], samples[1][4], samples[0][4] / samples[1][4]);
            }
        }
    }

    /// CPU allocator workload only: no title or GPU allocations. Full blocks
    /// surround a reusable range, as after sustained texture streaming.
    #[test]
    #[ignore = "local release performance measurement"]
    fn pool_cut_selection_benchmark() {
        static BUDGET: AtomicUsize = AtomicUsize::new(2);
        const PAGE: u64 = 64 << 10;
        for count in [8usize, 64, 512] {
            let mut pool = Pool::with_budget(2, &BUDGET);
            for i in 0..count {
                let id = pool.add(i as u64, BLOCK, 0);
                let block = pool.blocks[id].as_mut().unwrap();
                block.free = Ranges(BTreeMap::new());
                block.held = ((i * 37) % count) as u64 * PAGE;
            }
            pool.blocks[0].as_mut().unwrap().free = Ranges::new(2 * PAGE);
            pool.free_bytes = 2 * PAGE;
            let mut samples = Vec::new();
            for round in 0..8 {
                let began = std::time::Instant::now();
                for _ in 0..20_000 {
                    let (i, at) = std::hint::black_box(pool.cut(PAGE, PAGE, 0, Ripe::ALL, BLOCK)).unwrap().unwrap();
                    assert_eq!(i, 0);
                    pool.blocks[i].as_mut().unwrap().free.give(at, PAGE);
                    pool.free_bytes += PAGE;
                }
                if round != 0 { samples.push(began.elapsed().as_nanos() as f64 / 20_000.0); }
            }
            samples.sort_by(f64::total_cmp);
            eprintln!("pool selection: {count} blocks, median {:.1} ns/allocation, rounds={samples:?}", samples[3]);
            assert_eq!(pool.free_bytes, 2 * PAGE);
        }
    }

    #[test]
    fn six_mib_shared_buffers_use_exact_size_heaps_only() {
        let size = SHARED_SIX_MIB_BYTES;
        assert_eq!(cpu_buffer_geometry(CpuBuffer::Shared, size), Some((size, size)));
        assert_eq!(cpu_buffer_geometry(CpuBuffer::Upload, size), None);
        assert_eq!(cpu_buffer_geometry(CpuBuffer::Shared, size + 1), None);
        assert_eq!(cpu_buffer_geometry(CpuBuffer::Shared, BUFFER_MOST + 1), None);
        assert_eq!(cpu_buffer_geometry(CpuBuffer::Shared, 1), Some((64 << 10, BLOCK)));
    }

    #[test]
    fn six_mib_shared_heap_reuse_waits_for_final_owner_and_gpu_completion() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() { return; }
        let size = SHARED_SIX_MIB_BYTES;
        let (old, old_data) = cpu_buffer(&host.device, CpuBuffer::Shared, size).expect("shared buffer");
        let held = old.clone();
        // SAFETY: this test alone owns the mapping, whose length is size.
        unsafe { std::ptr::write_bytes(old_data, 0x6d, size as usize) };
        drop(old);
        let (other, other_data) = cpu_buffer(&host.device, CpuBuffer::Shared, size).expect("second shared buffer");
        // SAFETY: both buffers remain alive, with disjoint mappings of size bytes.
        unsafe {
            assert!(std::slice::from_raw_parts(other_data, size as usize).iter().all(|&x| x == 0));
            std::ptr::write_bytes(other_data, 0x2b, size as usize);
            assert!(std::slice::from_raw_parts(old_data, size as usize).iter().all(|&x| x == 0x6d));
        }
        let before = SHARED_SIX_MIB_REUSES.load(Ordering::Relaxed);
        drop(held);
        let list = host.new_list().expect("retirement test list");
        for _ in 0..128 {
            list.close();
            host.execute(&[&list]);
            list.reset();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let p = lock(&SHARED_SIX_MIB);
            let ready = p.free_bytes >= size;
            drop(p);
            if ready { break; }
            assert!(std::time::Instant::now() < deadline, "completed shared heap did not return");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (reused, data) = cpu_buffer(&host.device, CpuBuffer::Shared, size).expect("reused shared heap");
        assert!(SHARED_SIX_MIB_REUSES.load(Ordering::Relaxed) > before, "must reuse a heap, not only create another");
        // SAFETY: both mappings are live, size bytes each, and no GPU job uses them.
        unsafe {
            assert!(std::slice::from_raw_parts(data, size as usize).iter().all(|&x| x == 0));
            std::ptr::write_bytes(data, 0xa7, size as usize);
            assert!(std::slice::from_raw_parts(other_data, size as usize).iter().all(|&x| x == 0x2b));
        }
        drop((reused, other));
    }

    #[test]
    fn completed_cpu_pieces_return_without_waiting_behind_timed_pieces() {
        static BUDGET: AtomicUsize = AtomicUsize::new(1);
        const PAGE: u64 = 64 << 10;
        let pool = Box::leak(Box::new(Mutex::new(Pool::with_budget(1, &BUDGET))));
        let (first, second) = {
            let mut p = lock(pool);
            let block = p.add(123u64, 4 * PAGE, 0);
            let take = |p: &mut Pool<u64>| {
                let (i, at) = p.cut(PAGE, PAGE, now(), Ripe::ALL, 4 * PAGE).unwrap().unwrap();
                p.taken(i, at, PAGE, Ripe::ALL).unwrap().0
            };
            let a = take(&mut p);
            let b = take(&mut p);
            assert_eq!(a.block, block);
            p.give(a, u64::MAX - REST - 2);
            assert_eq!(p.blocks[block].as_ref().unwrap().held, 2 * PAGE);
            (a, b)
        };
        let completion = CompletedCpuPiece { to: pool, piece: second };
        assert_eq!(lock(pool).free_bytes, 2 * PAGE, "pending completion must not expose bytes");
        drop(completion);
        let mut p = lock(pool);
        assert_eq!(p.free_bytes, 3 * PAGE);
        assert_eq!(p.resting.len(), 1, "uncompleted timed range remains unavailable");
        assert_eq!(p.resting.front().unwrap().1, first);
        let (i, at) = p.cut(PAGE, PAGE, now(), Ripe::ALL, 4 * PAGE).unwrap().unwrap();
        assert_eq!((i, at), (second.block, second.start));
    }

    /// What size of buffer is cut from a block, and the piece it takes.
    #[test]
    fn buffers_up_to_four_mib_are_cut_at_multiples_of_64_kib() {
        assert_eq!(buffer_piece(0), Some(64 << 10));
        assert_eq!(buffer_piece(1), Some(64 << 10));
        assert_eq!(buffer_piece(64 << 10), Some(64 << 10));
        assert_eq!(buffer_piece((64 << 10) + 1), Some(128 << 10));
        assert_eq!(buffer_piece(BUFFER_MOST), Some(BUFFER_MOST));
        assert_eq!(buffer_piece(BUFFER_MOST + 1), None);
        assert_eq!(buffer_piece(64 << 20), None);
    }

    /// Upload and shared buffers cut from blocks: apart, mapped, all zeros
    /// (also a piece used again after its rest), known as cut from a block,
    /// and their pieces back in the pool once they go.
    #[test]
    fn buffers_cut_from_blocks_start_as_zeros_and_come_back() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
            let a = cpu_buffer(&host.device, kind, 1000).expect("a buffer");
            let b = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
            assert!(in_block(&a.0) && in_block(&b.0));
            // SAFETY: plain queries of live buffers.
            let (at_a, at_b) = unsafe { (a.0.GetGPUVirtualAddress(), b.0.GetGPUVirtualAddress()) };
            assert!(at_a.abs_diff(at_b) >= 1000, "{kind:?}: the buffers overlap");
            // SAFETY: the buffers' mappings.
            unsafe {
                assert!(std::slice::from_raw_parts(a.1, 1000).iter().all(|&x| x == 0));
                std::ptr::write_bytes(a.1, 0xab, 1000);
                std::ptr::write_bytes(b.1, 0xcd, 70_000);
            }
            drop((a, b));
            // Past the rest, the same pieces are cut again, and zeroed.
            std::thread::sleep(std::time::Duration::from_millis(REST + 100));
            let mut again = Vec::new();
            for _ in 0..4 {
                let c = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
                // SAFETY: the buffer's mapping.
                assert!(unsafe { std::slice::from_raw_parts(c.1, 70_000) }.iter().all(|&x| x == 0), "{kind:?}: not zeros");
                again.push(c);
            }
        }
        // A committed buffer is not one.
        let (own, _) = host.upload_buffer_own(4096).expect("a buffer");
        assert!(!in_block(&own));
    }

    /// The card reads what the CPU wrote into an upload buffer cut from a
    /// block, and writes a shared buffer cut from a block where the CPU
    /// reads it: buffers at other places than a block's start, beside
    /// others in the same block.
    #[test]
    fn the_card_reads_and_writes_buffers_cut_from_blocks() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        const LEN: usize = 100_000;
        let device = &host.device;
        // Two of each, so that the second lies past the first in its block.
        let _first_upload = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
        let _first_shared = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
        let (from, from_data) = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
        let (to, to_data) = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
        let pattern: Vec<u8> = (0..LEN).map(|i| (i * 7 + i / 251) as u8).collect();
        // SAFETY: the buffers' mappings, `LEN` bytes each.
        unsafe {
            std::ptr::copy_nonoverlapping(pattern.as_ptr(), from_data, LEN);
            std::ptr::write_bytes(to_data, 0xee, LEN);
        }
        // SAFETY: plain object creation and a copy between two live
        // buffers, waited for before they go.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .expect("a queue");
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("a list");
            list.CopyBufferRegion(&to, 0, &from, 0, LEN as u64);
            list.Close().expect("the list closed");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("a command list"))]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
            queue.Signal(&fence, 1).expect("a signal");
            let started = std::time::Instant::now();
            while fence.GetCompletedValue() < 1 {
                assert!(started.elapsed() < std::time::Duration::from_secs(10), "the copy never ran");
                std::thread::yield_now();
            }
            assert!(std::slice::from_raw_parts(to_data, LEN) == pattern.as_slice(), "the card's copy differs");
        }
    }

    /// Acceptance: buffers of 64 KiB, the size most are, cut from a block
    /// against made each as an allocation of its own (what the threads that
    /// translate and submit lists made 60 to 90 a second of, each kind, in
    /// a play log of 2026-11-28). Prints both times; with
    /// `VICTORY_ACCEPTANCE=1`, in a release build and a run of its own
    /// (`cargo test --release -p victory-gpu --lib acceptance_buffers --
    /// --test-threads=1`), fails unless the pool is at least five times as
    /// fast. Measured 118 to 139 times on an RTX 5070 Ti.
    #[test]
    fn acceptance_buffers_cut_from_blocks() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        const N: usize = 256;
        const SIZE: u64 = 64 << 10;
        let best_of = |work: &mut dyn FnMut()| {
            (0..3)
                .map(|_| {
                    let began = std::time::Instant::now();
                    work();
                    began.elapsed()
                })
                .min()
                .unwrap_or_default()
        };
        for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
            let own = best_of(&mut || {
                let made: Vec<_> = (0..N)
                    .map(|_| match kind {
                        CpuBuffer::Upload => host.upload_buffer_own(SIZE),
                        CpuBuffer::Shared => host.shared_buffer_own(SIZE),
                    })
                    .collect();
                assert!(made.iter().all(Option::is_some));
            });
            // The block is made first, once, as a frame's first buffer
            // would make it; what is timed is a frame's buffers after it.
            drop(cpu_buffer(&host.device, kind, SIZE));
            let cut = best_of(&mut || {
                let made: Vec<_> = (0..N).map(|_| cpu_buffer(&host.device, kind, SIZE)).collect();
                assert!(made.iter().all(Option::is_some));
            });
            let ratio = own.as_secs_f64() / cut.as_secs_f64().max(1e-9);
            eprintln!(
                "acceptance: {N} {kind:?} buffers of 64 KiB: own allocations {:.3} ms, cut from a block {:.3} ms, {ratio:.1} times as fast",
                own.as_secs_f64() * 1e3,
                cut.as_secs_f64() * 1e3
            );
            let checked = std::env::var_os("VICTORY_ACCEPTANCE").is_some_and(|v| v == "1");
            assert!(!checked || cfg!(debug_assertions) || ratio >= 5.0, "{kind:?}: {ratio:.2} times as fast, asked for 5");
        }
    }

    /// Textures of 4 KiB multiples go to blocks of their own when kept
    /// apart; everything else, and everything when not, to the others.
    #[test]
    fn small_textures_are_cut_from_blocks_of_their_own() {
        let small = |alignment: u64, apart: bool| pool_for(alignment, apart).1;
        assert!(small(4096, true));
        assert!(!small(64 << 10, true));
        assert!(!small(4 << 20, true));
        assert!(!small(4096, false));
        assert!(std::ptr::eq(pool_for(4096, true).0, &SMALL));
        assert!(std::ptr::eq(pool_for(64 << 10, true).0, &TEXTURES));
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    /// A piece is cut from the fullest block with room, so that a sparse
    /// block empties as its pieces go and is let go.
    #[test]
    fn pieces_are_cut_from_the_fullest_block_with_room() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        // Two blocks: a quarter of each taken in eight pieces.
        let mut pieces = Vec::new();
        for _ in 0..16 {
            pieces.push(pool.take(BLOCK / 32, 65536, 0, make).unwrap().0);
        }
        let first = pieces[0].block;
        let mut more = Vec::new();
        while more.len() < 32 {
            let (p, _, _) = pool.take(BLOCK / 32, 65536, 0, make).unwrap();
            more.push(p);
        }
        assert!(pool.blocks() >= 2);
        // Every piece of the first block but one back: it is the sparse one.
        let (sparse, dense): (Vec<Piece>, Vec<Piece>) = pieces.into_iter().chain(more).partition(|p| p.block == first);
        let kept = sparse[0];
        for p in sparse.into_iter().skip(1) {
            pool.give(p, 0);
        }
        pool.rested(REST);
        let (p, _, _) = pool.take(BLOCK / 32, 65536, REST, make).unwrap();
        assert_ne!(p.block, kept.block, "a new piece goes to a fuller block");
        assert!(dense.iter().any(|d| d.block == p.block));
        // The last piece of the sparse block back: the block goes.
        let blocks = pool.blocks();
        pool.give(kept, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), blocks - 1);
        assert_eq!(pool.fullness().iter().sum::<u64>(), pool.blocks() as u64);
    }

    #[test]
    fn the_census_counts_what_is_free_resting_and_how_full_blocks_are() {
        let mut pool: Pool<u32> = Pool::new(2);
        let (kept, ..) = pool.take(BLOCK / 2, 64 << 10, 0, || Some(1)).unwrap();
        let (given, ..) = pool.take(1 << 20, 64 << 10, 0, || Some(1)).unwrap();
        assert_eq!((kept.start, given.start), (0, BLOCK / 2));
        let c = pool.census();
        assert_eq!((c.blocks, c.empty, c.ranges, c.resting), (1, 0, 1, 0));
        assert_eq!(c.free, BLOCK / 2 - (1 << 20));
        assert_eq!(c.full, [0, 0, 1, 0]);
        // A piece given back rests: neither held nor free.
        pool.give(given, 0);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.full), (1 << 20, BLOCK / 2 - (1 << 20), [0, 0, 1, 0]));
        pool.reclaim(REST, 2, false);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.ranges, c.largest, c.wide), (0, BLOCK / 2, 1, BLOCK / 2, BLOCK / 2));
        assert_eq!(c.full, [0, 0, 1, 0]);
    }

    #[test]
    fn budget_room_tracks_free_ranges_through_release_reuse_and_trim() {
        let mut pool = Pool::new(2);
        let (first, ..) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (second, ..) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        assert_eq!(pool.free_bytes, 0);
        pool.give(first, 0);
        pool.reclaim(REST - 1, 2, false);
        assert_eq!(pool.free_bytes, 0);
        assert!(pool.take(1, 1, REST - 1, || None).is_none());
        assert_eq!(pool.free_bytes, 0);

        pool.reclaim(REST, 2, false);
        assert_eq!(pool.free_bytes, BLOCK / 2);
        let (reused, ..) = pool.take(BLOCK / 2, 1, REST, || None).unwrap();
        assert_eq!(reused, first);
        assert_eq!(pool.free_bytes, 0);
        pool.give(reused, REST);
        pool.give(second, REST);
        pool.reclaim(2 * REST, 2, true);
        assert_eq!(pool.free_bytes, BLOCK);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.free_bytes, 0);
    }

    #[test]
    fn rejected_texture_placement_stays_charged_until_reclaim() {
        static POOL: Mutex<Pool<u32>> = Mutex::new(Pool::new(2));
        let (piece, ..) = take_from(&POOL, BLOCK / 4, 1, || Ripe::ALL, || Some(1)).unwrap();
        let mut pool = lock(&POOL);
        assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
        // CreatePlacedResource failed. Return the reservation without a live texture.
        pool.give(piece, 0);
        pool.reclaim(REST - 1, 2, false);
        assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
        assert_eq!(pool.free_bytes, pool.census().free);
        pool.reclaim(REST, 2, false);
        assert_eq!(pool.free_bytes, BLOCK);
    }

    #[test]
    fn textures_are_counted_by_their_piece() {
        assert_eq!([0x1_0000, 0x1_0001, 0x4_0000, 0x10_0000, 0x40_0000, 0x40_0001].map(class), [0, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn empty_texture_blocks_scale_only_when_opted_in() {
        for (gib, without_ripe, with_ripe) in [
            // Without a ripe target: a 32nd of the card, at least STAGING_KEPT (2 since 62c13818).
            (1u64, 2, 12),
            (8, 4, 12),
            (12, 6, 12),
            (16, 8, 12),
            (24, 12, 12),
            (32, 16, 16),
            (256, SPARE_KEPT, SPARE_KEPT),
        ] {
            let budget = gib << 30;
            for (percent, legacy) in [(84, SPARE_KEPT), (85, SPARE), (86, SPARE)] {
                let memory = Some([budget, (budget * percent).div_ceil(100), 0, 0]);
                let limit = spares(memory, true);
                for (ripe_ahead, expected) in [
                    (None, legacy),
                    (Some(0), legacy.min(without_ripe)),
                    (Some(DEFAULT_RIPE_BLOCKS), legacy.min(with_ripe)),
                    (Some(16), legacy.min(without_ripe.max(16))),
                ] {
                    let texture_limit = texture_spares(memory, limit, ripe_ahead);
                    assert_eq!(texture_limit, expected, "{gib} GiB at {percent}%, ripe={ripe_ahead:?}");
                    if let Some(ripe) = ripe_ahead {
                        assert_eq!(ripe.min(texture_limit), ripe.min(limit));
                    }
                }
                // room() selects SPARE under host pressure even when the card has room.
                assert_eq!(texture_spares(memory, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
            }
        }
        assert_eq!(texture_spares(None, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
        assert_eq!(
            texture_spares(Some([8 << 30, 1 << 30, 0, 0]), SPARE_KEPT, Some(SPARE_KEPT + 1)),
            SPARE_KEPT
        );
    }

    #[test]
    fn texture_scaling_does_not_trim_more_staging_or_buffer_blocks() {
        let memory = Some([8 << 30, 1 << 30, 0, 0]);
        let limit = spares(memory, true);
        let scaled = texture_spares(memory, limit, Some(0)); // Lowest cap with room.
        for (most, expected) in [(SPARE_KEPT, scaled), (STAGING_KEPT, STAGING_KEPT), (BUFFERS_KEPT, BUFFERS_KEPT)] {
            let mut pool = Pool::new(most);
            for i in 0..SPARE_KEPT {
                pool.add(i, BLOCK, 0);
            }
            pool.reclaim(0, limit, true);
            assert_eq!(pool.blocks(), most);
            // The per-allocation rested() path passes the shared limit to reclaim.
            pool.reclaim(0, scaled, false);
            assert_eq!(pool.blocks(), expected);
        }
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn staging_reuses_a_smaller_block_after_out_of_memory() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;

        let mib = 1 << 20;
        let mut attempts = Vec::new();
        let mut pool = Pool::new(0);
        let mut growth = StagingGrowth { preferred: BLOCK, retry_full_at: 0 };
        let (first, size, _) = pool.take_sized(8 * mib, 512, 0, Ripe::ALL, || {
            growth.make(8 * mib, 0, |size| {
                attempts.push(size);
                if size > 16 * mib { Err(E_OUTOFMEMORY.into()) } else { Ok(size) }
            }).ok()
        }).unwrap();
        assert_eq!(attempts, [64 * mib, 32 * mib, 16 * mib]);
        assert_eq!(size, 16 * mib);
        let (second, _, _) = pool.take_sized(8 * mib, 512, 0, Ripe::ALL, || panic!("reuse the smaller block")).unwrap();
        assert_eq!(first.block, second.block);
        assert_eq!(second.start, 8 * mib);
        assert_eq!(pool.census().full, [0, 0, 0, 1]);
        assert_eq!(pool.fullness(), [0, 0, 0, 1]);
        assert_eq!(pool.free_bytes, 0);
        pool.give(first, 0);
        pool.give(second, 0);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 0);
        assert_eq!(pool.free_bytes, 0);
        assert_eq!(growth.make(8 * mib, 100, Ok).unwrap().1, 16 * mib);
        assert_eq!(growth.make(8 * mib, 500, Ok).unwrap().1, BLOCK);
    }

    #[test]
    fn staging_only_retries_out_of_memory_and_keeps_room_for_the_request() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};

        let mib = 1 << 20;
        let mut attempts = Vec::new();
        let mut growth = StagingGrowth { preferred: BLOCK, retry_full_at: 0 };
        let (size, error) = growth.make::<()>(17 * mib, 0, |size| {
            attempts.push(size);
            Err(E_OUTOFMEMORY.into())
        }).unwrap_err();
        assert_eq!((size, error.code()), (17 * mib, E_OUTOFMEMORY));
        assert_eq!(attempts, [64 * mib, 32 * mib, 17 * mib]);

        attempts.clear();
        let (size, error) = growth.make::<()>(mib, 0, |size| {
            attempts.push(size);
            Err(E_INVALIDARG.into())
        }).unwrap_err();
        assert_eq!((size, error.code()), (64 * mib, E_INVALIDARG));
        assert_eq!(attempts, [64 * mib]);
    }

    #[test]
    fn host_spare_budget_is_independent_of_vram_and_recovers() {
        assert_eq!(host_spares(SPARE_KEPT, false, false, false), (STAGING_KEPT, BUFFERS_KEPT));
        assert_eq!(host_spares(SPARE_KEPT, false, true, false), (1, 1));
        assert_eq!(host_spares(SPARE_KEPT, true, false, false), (0, 1));
        assert_eq!(host_spares(SPARE_KEPT, false, false, true), (0, 0));
        assert_eq!(host_spares(SPARE, false, false, false), (SPARE, BUFFERS_KEPT));
    }

    #[test]
    fn smaller_texture_blocks_cut_and_count_actual_bytes() {
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(SPARE));
        let block_size = 16 << 20;
        // Pieces over half a 16 MiB block are not pooled when ripe.ahead == 0.
        let too_big = take_from_with_growth(&POOL, 12 << 20, 65536, block_size, || Ripe::ALL, || {
            BlockGrowth::Attempted(Some((1, block_size)))
        });
        assert!(too_big.is_none());

        let (piece, id, reused) = take_from_with_growth(&POOL, 4 << 20, 65536, block_size, || Ripe::ALL, || {
            BlockGrowth::Attempted(Some((42, block_size)))
        })
        .unwrap();
        assert_eq!((piece.start, piece.len, id, reused), (0, 4 << 20, 42, false));
        let pool = lock(&POOL);
        assert_eq!(pool.bytes(), block_size);
        assert_eq!(pool.census().bytes, block_size);
        assert_eq!(pool.free_bytes, 12 << 20);
    }

    #[test]
    fn host_budget_survives_four_hundred_allocation_cycles() {
        // Independent fixture budgets: no modifications to production globals.
        static BUDGET: AtomicUsize = AtomicUsize::new(0);
        BUDGET.store(0, Ordering::Relaxed);
        let mut pool = Pool::with_budget(STAGING_KEPT, &BUDGET);
        // Hold half a block across all cycles. A resting piece cannot be
        // reclaimed or reused until REST has elapsed.
        let (live, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1u32)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        pool.rested(REST - 1);
        assert_eq!(pool.resting.len(), 1);
        assert_eq!(pool.blocks(), 1);
        for i in 0..400u64 {
            let tick = REST + i * (REST + 1);
            // Fill the free half of the live block, then force one new
            // block. Returning both must leave no entirely idle blocks.
            let (half, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(3)).unwrap();
            assert_eq!(half.block, live.block);
            let (piece, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(4)).unwrap();
            assert_ne!(piece.block, live.block);
            pool.give(half, tick);
            pool.give(piece, tick);
            pool.rested(tick + REST);
            assert_eq!(pool.census().empty, 0);
            assert_eq!(pool.blocks(), 1);
            assert!(pool.blocks[live.block].is_some());
            assert!(pool.blocks[piece.block].is_none());
        }
        // Recovery restores a bounded spare budget on the allocation path.
        BUDGET.store(2, Ordering::Relaxed);
        for i in 0..4 {
            pool.add(i, BLOCK, 0);
        }
        pool.reclaim(1_000_000, BUDGET.load(Ordering::Relaxed), true);
        assert_eq!(pool.census().empty, 2);
        assert_eq!(pool.blocks(), 3);
        BUDGET.store(0, Ordering::Relaxed);
        pool.rested(1_000_001);
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, BLOCK, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn speculative_staging_deferral_leaves_required_growth_available() {
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(STAGING_KEPT));
        let deferred = take_from_with_growth(&POOL, 512, 512, BLOCK, || Ripe::ALL, || BlockGrowth::Deferred);
        assert!(deferred.is_none());
        assert_eq!(lock(&POOL).retry_growth_at, 0);

        let (_, block, reused) = take_from(&POOL, 512, 512, || Ripe::ALL, || Some(7)).unwrap();
        assert_eq!(block, 7);
        assert!(!reused);
    }

    /// A block is made with the pool's lock let go (making one waits for
    /// residency, up to a second near the card's budget), it is marked with
    /// the submissions begun after its making, and a block made ahead is
    /// counted off again whether it was made or not.
    #[test]
    fn blocks_are_made_with_the_pool_let_go() {
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(SPARE_KEPT));
        let made = std::cell::Cell::new(0u64);
        let make = || {
            assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
            made.set(made.get() + 1);
            Some(made.get())
        };
        // Ten more submissions begun for every block made: a mark taken
        // before a making would be ten lower.
        let ripe = || Ripe { started: made.get() * 10, finished: 0, ahead: 2 };
        let (piece, memory, again) = take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap();
        assert_eq!((piece.start, memory, again), (0, 1, false));
        assert_eq!(made.get(), 2, "one more made ahead");
        {
            let p = lock(&POOL);
            let marks: Vec<u64> = p.blocks.iter().flatten().map(|b| b.made).collect();
            assert_eq!(marks, [10, 20]);
            assert_eq!(p.making_ahead, 0);
            assert_eq!(p.free_bytes, BLOCK + BLOCK / 2);
        }
        // Block 2 is empty, so one more is made ahead; then that one fails.
        assert_eq!(take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap().1, 1);
        assert_eq!(made.get(), 3);
        let refuse = || {
            assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
            None
        };
        let full = || Ripe { started: 100, finished: 100, ahead: 4 };
        assert!(take_from(&POOL, BLOCK / 2, 65536, full, refuse).is_some(), "cut from a block there is");
        let p = lock(&POOL);
        assert_eq!(p.making_ahead, 0, "a block not made is counted off");
        assert!(!p.may_grow(now()), "and blocks are not asked for again at once");
        assert_eq!(p.free_bytes, p.census().free);
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(pool.free_bytes, pool.census().free);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// Milliseconds calls took, summed up: mean, median, 99th percentile,
    /// longest.
    fn spread(mut ms: Vec<f64>) -> String {
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
        format!(
            "{} calls: mean {:.3} ms, median {:.3}, 99th {:.3}, longest {:.3}",
            ms.len(),
            ms.iter().sum::<f64>() / ms.len() as f64,
            at(0.5),
            at(0.99),
            ms[ms.len() - 1]
        )
    }

    /// A texture of `side` x `side` RGBA8, one level: 4 x side^2 bytes.
    fn square(side: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: side,
            Height: side as u32,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    /// Bench (`--ignored --nocapture`, with `VICTORY_RIPE_BLOCKS=0`): a
    /// thread places textures of 256 KiB, which blocks with pieces have
    /// room for, while another places textures of 24 MiB, which need a new
    /// block every second one.
    #[test]
    #[ignore]
    fn bench_textures_placed_while_another_thread_makes_blocks() {
        let Some(host) = crate::host::host() else { return };
        let (small, big) = (square(256), square(2560));
        let stop = std::sync::atomic::AtomicBool::new(false);
        // SAFETY: valid descriptions, here and below.
        let mut keep: Vec<ID3D12Resource> = (0..4).filter_map(|_| unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON) }).collect();
        let mut ms = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut held = std::collections::VecDeque::new();
                while !stop.load(Ordering::Relaxed) {
                    held.extend(unsafe { texture(&host.device, &big, D3D12_RESOURCE_STATE_COMMON) });
                    if held.len() > 16 {
                        held.pop_front();
                    }
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            for _ in 0..1000 {
                let began = std::time::Instant::now();
                keep.extend(unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON) });
                ms.push(began.elapsed().as_secs_f64() * 1e3);
            }
            stop.store(true, Ordering::Relaxed);
        });
        eprintln!(
            "textures of 256 KiB placed while another thread makes blocks: {}",
            spread(ms)
        );
    }



    /// Bench (`--ignored --nocapture`): a thread stages pieces of 64 KiB
    /// while another stages pieces of 8 MiB and keeps them, so that new
    /// staging blocks are made.
    #[test]
    #[ignore]
    fn bench_staging_while_another_thread_makes_blocks() {
        let Some(host) = crate::host::host() else { return };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut ms = Vec::new();
        let mut keep = Vec::new();
        keep.extend(staging(host, 64 << 10));
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut held = std::collections::VecDeque::new();
                while !stop.load(Ordering::Relaxed) {
                    held.extend(staging(host, 8 << 20));
                    if held.len() > 64 {
                        held.pop_front();
                    }
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            for _ in 0..1000 {
                let began = std::time::Instant::now();
                keep.extend(staging(host, 64 << 10));
                ms.push(began.elapsed().as_secs_f64() * 1e3);
            }
            stop.store(true, Ordering::Relaxed);
        });
        eprintln!(
            "staging of 64 KiB while another thread makes staging blocks: {}",
            spread(ms)
        );
    }

    /// Threads that place textures at once, some of them making new blocks
    /// (outside the pool's lock, [`take_from`]), get every texture,
    /// each in a piece of its own.
    #[test]
    fn threads_that_place_textures_at_once_make_blocks_and_keep_their_pieces_apart() {
        let Some(host) = crate::host::host() else { return };
        // 4 MiB each: 16 to a block, so 8 threads of 24 need new blocks
        // while others place theirs.
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 1024,
            Height: 1024,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let made: Vec<ID3D12Resource> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        (0..24)
                            // SAFETY: a valid description.
                            .filter_map(|_| unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(made.len(), 8 * 24, "every texture was placed");
        // Each texture's piece is its own: no two of a block overlap.
        let pool = lock(&TEXTURES);
        let mut taken: Vec<(usize, u64, u64)> = Vec::new();
        for (i, block) in pool.blocks.iter().enumerate() {
            let Some(block) = block else { continue };
            let mut at = 0;
            for (&start, &len) in &block.free.0 {
                if start > at {
                    taken.push((i, at, start));
                }
                at = start + len;
            }
            if at < BLOCK {
                taken.push((i, at, BLOCK));
            }
        }
        let held: u64 = taken.iter().map(|&(_, a, b)| b - a).sum();
        drop(pool);
        assert!(held >= 8 * 24 * (4 << 20), "the pieces held cover every texture");
        drop(made);
        // SAFETY: plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
    }

    /// Threads that stage at once, some making new staging blocks (outside
    /// the pool's lock), each get pieces of their own that begin as zeros.
    #[test]
    fn threads_that_stage_at_once_get_zeroed_pieces_of_their_own() {
        let Some(host) = crate::host::host() else { return };
        const BYTES: usize = 8 << 20;
        // Bytes looked at: upload memory is write-combined, and the CPU
        // reads it slowly. One in every 4 KiB, and the last.
        let looked = |data: *mut u8| (0..BYTES).step_by(4096).chain([BYTES - 1]).map(move |i| unsafe { *data.add(i) });
        std::thread::scope(|s| {
            for t in 0..8u8 {
                s.spawn(move || {
                    // 8 of 8 MiB a thread: 64 MiB each, so new blocks are made.
                    let pieces: Vec<_> = (0..8).filter_map(|_| staging(host, BYTES as u64)).collect();
                    assert_eq!(pieces.len(), 8);
                    for (_, _, _, data) in &pieces {
                        // SAFETY: the piece's mapping, ours alone.
                        unsafe {
                            assert!(looked(*data).all(|b| b == 0), "a piece is not zeros");
                            std::ptr::write_bytes(*data, t + 1, BYTES);
                        }
                    }
                    for (_, _, _, data) in &pieces {
                        assert!(looked(*data).all(|b| b == t + 1), "another thread wrote this piece");
                    }
                });
            }
        });
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn pool_selection_does_not_credit_small_pool_free_space_to_64k_aligned_uploads() {
        const KIB: u64 = 1024;
        const MIB: u64 = 1 << 20;
        let mut textures = Pool::<u32>::new(2);
        let mut small = Pool::<u32>::new(2);
        small.add(1, BLOCK, 0);
        // `TEXTURES` empty, `SMALL` has 64 MiB free: a 4 MiB / 64 KiB-aligned
        // upload selects `TEXTURES` under `VICTORY_POOL_SMALL_APART` and sees
        // zero reusable space.
        assert!(!can_reuse_in_pools(&mut textures, &mut small, 4 * MIB, 64 * KIB, true, 0, Ripe::ALL));
        // Exact 4 KiB alignment selects `SMALL` and reuses its free block.
        assert!(can_reuse_in_pools(&mut textures, &mut small, 16 * KIB, 4 * KIB, true, 0, Ripe::ALL));
        // With `VICTORY_POOL_SMALL_APART=0`, both alignments share `TEXTURES`;
        // an unaligned remainder `[4 KiB, 64 KiB)` cannot satisfy a 60 KiB
        // request at 64 KiB alignment (`4 KiB` rounds up to `64 KiB`).
        textures.add(2, 64 * KIB, 0);
        let (piece, _, _) = textures
            .take_sized(4 * KIB, 4 * KIB, 0, Ripe::ALL, || None)
            .expect("4 KiB prefix");
        assert!(!can_reuse_in_pools(&mut textures, &mut small, 60 * KIB, 64 * KIB, false, 0, Ripe::ALL));
        assert!(can_reuse_in_pools(&mut textures, &mut small, 60 * KIB, 4 * KIB, false, 0, Ripe::ALL));
        textures.give(piece, 0);
    }

    #[test]
    fn deferred_growth_declines_without_backoff_when_reusable_range_was_taken() {
        static TEST_POOL: Mutex<Pool<u32>> = Mutex::new(Pool::new(2));
        let ripe = || Ripe::ALL;
        // Seed one 64 KiB block with a single 64 KiB range by allowing one growth.
        let TakeOutcome::Taken((first_piece, _, _)) = take_from_detailed(
            &TEST_POOL,
            64 << 10,
            64 << 10,
            BLOCK,
            ripe,
            || BlockGrowth::Attempted(Some((1u32, 64 << 10))),
        ) else {
            panic!("initial block");
        };
        // A second thread whose reusable range was just taken declines growth at
        // the dynamic reserve via `BlockGrowth::Deferred` (or `ReuseOnly` guard).
        let second = take_from_detailed(&TEST_POOL, 64 << 10, 64 << 10, BLOCK, ripe, || BlockGrowth::Deferred);
        assert!(matches!(second, TakeOutcome::Deferred), "allocation must defer when reusable range is gone");
        assert!(lock(&TEST_POOL).may_grow(now()), "deferred reserve check must not start failure backoff");
        assert_eq!(lock(&TEST_POOL).blocks(), 1, "no second block may be allocated");
        let _guard = set_first_upload_growth(crate::resource::FirstUploadGrowth::ReuseOnly);
        let third = take_from_detailed(&TEST_POOL, 64 << 10, 64 << 10, BLOCK, ripe, || {
            panic!("ReuseOnly must short-circuit before calling growth closure")
        });
        assert!(matches!(third, TakeOutcome::Deferred));
        drop(_guard);
        lock(&TEST_POOL).give(first_piece, 0);
    }
}
