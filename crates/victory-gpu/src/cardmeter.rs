//! What the card's time goes to, by kind of list, in every run.
//!
//! The card's clock (`crate::host`) says how long the card had work of
//! ours, not which work. The timing run (`VICTORY_GPU_TIMING`) names every
//! title command but sends each list on its own, which changes the frame,
//! and it never timed the lists the layer adds for itself: the one that
//! brings copies in the card's memory up to date and hashes their pieces
//! again, and the one that compares pieces after a submission's lists.
//! Run 187's table left 64 ms a frame of card time unexplained beside
//! them (40 ms by the count outside timing runs); with draw windows off
//! the card is the frame's limit (run 225: 85 to 98 % busy), so that sum
//! decides what is worth changing.
//!
//! Here a list gets one timestamp where it begins and one where it ends,
//! both resolved into one read-back buffer by the list itself. The card
//! writes them when it gets there; a pair is read only when its command
//! list may safely reset or be destroyed, after completion or discard.
//! A delay alone cannot prove that a recorded list has even been submitted.
//! Its length goes to the totals by kind. So the frame-rate
//! line's card figures are of the frames of a moment ago: right for the
//! usual frame, not for placing one long frame.
//!
//! On by default in every build, diagnostics or not (it is the card's time by kind of list that
//! `VICTORY_GPU_TIMING` cannot give without changing the frame); `VICTORY_CARD_METER=0` turns it off. Two
//! queries and a resolve a list. The frame-rate line is followed by the
//! per-kind totals ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::core::Interface;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

/// What a timed list is.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Ours: changed bytes go up to copies in the card's memory and their
    /// pieces are hashed again (`Host::card_before`).
    Sync,
    /// Ours: the compare of the pieces a submission's shaders may have
    /// written, and the fetch of the flagged ones inside the flight.
    Check,
    /// Every other host list: the title's own, our present copies.
    Lists,
    /// Inside one of those: from where a pipeline is bound to where the
    /// next one is, or the list ends ([`begin_named`]).
    Pipeline,
}

/// Since the last frame-rate line: microseconds and lists of ours that bring
/// the card's copies up to date (sync), of ours that compare (check), and of
/// every other host list.
static TOTALS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Maximum simultaneously owned pairs of timestamps.
const PAIRS: u32 = 32768;

/// Query slots belong to a command-list recording until its owner may reset
/// or destroy it. Wall time cannot prove completion: a list can remain
/// recorded but unsubmitted for seconds, or the GPU can stall under pressure.
struct Slots {
    free: Vec<u32>,
    owners: std::collections::HashMap<usize, Vec<(u32, Kind)>>,
    skipped: u64,
}

impl Slots {
    fn new(count: u32) -> Self {
        Self { free: (0..count).rev().collect(), owners: Default::default(), skipped: 0 }
    }

    fn take(&mut self, owner: usize, kind: Kind) -> Option<u32> {
        let Some(pair) = self.free.pop() else { self.skipped += 1; return None };
        self.owners.entry(owner).or_default().push((pair, kind));
        Some(pair)
    }
}

/// A pair being recorded: its place in the ring, or none.
#[derive(Clone, Copy)]
pub(crate) struct Span(u32);

impl Span {
    pub(crate) const NONE: Span = Span(u32::MAX);
    /// For keeping in an atomic.
    pub(crate) fn raw(self) -> u32 {
        self.0
    }
    pub(crate) fn from_raw(raw: u32) -> Span {
        Span(raw)
    }
}

struct Meter {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer's bytes, mapped for good.
    mapped: usize,
    /// Ticks a second of the queue's clock.
    frequency: u64,
    slots: Slots,
    /// What the list of a pair mostly is ([`end_named`]), by place, until
    /// the pair is read.
    names: std::collections::HashMap<u32, String>,
    /// Since the last table: by name, the lists and their microseconds.
    by_name: std::collections::HashMap<String, (u64, u64)>,
    /// The same by pipeline ([`begin_named`]): the times it was bound and
    /// the microseconds until the next one was.
    by_pipeline: std::collections::HashMap<String, (u64, u64)>,
    /// Frames since the last table.
    frames: u64,
    /// What each place held when its preceding owner released it: a discarded
    /// recording did not resolve new timestamps and must not count stale data.
    seen: Vec<(u64, u64)>,
}

// SAFETY: host objects (free-threaded) and a mapping only read, behind a lock.
unsafe impl Send for Meter {}

static METER: Mutex<Option<Option<Meter>>> = Mutex::new(None);

/// Whether lists are timed.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_CARD_METER") {
        Some(v) => v != "0",
        // On in every build: two timestamps and a resolve a list.
        None => true,
    })
}

fn make() -> Option<Meter> {
    let host = crate::host::host()?;
    let device = &host.device;
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut back: Option<ID3D12Resource> = None;
    let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(PAIRS) * 16,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    // SAFETY: plain object creation; the buffer is mapped once and stays so.
    unsafe {
        device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: PAIRS * 2, NodeMask: 0 },
                &mut heap,
            )
            .ok()?;
        device
            .CreateCommittedResource(&readback, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back)
            .ok()?;
        let (heap, back) = (heap?, back?);
        let mut mapped = std::ptr::null_mut();
        back.Map(0, None, Some(&mut mapped)).ok()?;
        let frequency = host.timestamp_frequency();
        if mapped.is_null() || frequency == 0 {
            return None;
        }
        tracing::info!(
            "the card's time is measured by kind of list, a timestamp where each list begins and ends (VICTORY_CARD_METER=0: not)"
        );
        Some(Meter {
            heap,
            back,
            mapped: mapped as usize,
            frequency,
            slots: Slots::new(PAIRS),
            names: Default::default(),
            by_name: Default::default(),
            by_pipeline: Default::default(),
            frames: 0,
            seen: vec![(0, 0); PAIRS as usize],
        })
    }
}

/// For the frame-rate line, over `frames` frames: the card's time per frame
/// by kind of list, as read since the last line (of the frames a moment ago,
/// see the module's notes).
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let [sync_us, syncs, check_us, checks, lists_us, lists] = [0, 1, 2, 3, 4, 5].map(|i| TOTALS[i].swap(0, Relaxed));
    let ms = |us: u64| us as f64 / 1e3 / frames;
    tracing::info!(
        "the card's time per frame by kind of list (card meter, read a second after the frames): {:.1} ms in the title's \
         {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
         {:.1} ms in {:.0} of our compare lists",
        ms(lists_us),
        lists as f64 / frames,
        ms(sync_us),
        syncs as f64 / frames,
        ms(check_us),
        checks as f64 / frames
    );
}

/// A list of `kind` begins here: the first timestamp of a pair.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, kind: Kind) -> Span {
    if !on() {
        return Span::NONE;
    }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = meter.get_or_insert_with(make) else {
        return Span::NONE;
    };
    // Exhaustion skips measurement only; no query still owned by a recorded
    // or executing list may be overwritten to make room for a new sample.
    let Some(pair) = m.slots.take(list.as_raw() as usize, kind) else { return Span::NONE };
    // SAFETY: an open list and our query heap.
    unsafe { list.EndQuery(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2) };
    Span(pair)
}

/// The list ends here: the pair's second timestamp, and both go to the
/// read-back buffer when resolve() is recorded at the end of the list.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, span: Span) {
    if span.0 == u32::MAX {
        return;
    }
    let meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_ref() else {
        return;
    };
    // SAFETY: an open list, our heap and our read-back buffer, the pair's
    // own sixteen bytes of it.
    unsafe {
        list.EndQuery(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, span.0 * 2 + 1);
    }
}

/// Merge only adjacent pairs owned by this recording. Other threads may
/// interleave allocations; their incomplete queries must never be resolved.
fn resolve_ranges(pairs: &[(u32, Kind)]) -> Vec<(u32, u32)> {
    let mut sorted: Vec<u32> = pairs.iter().map(|&(pair, _)| pair).collect();
    sorted.sort_unstable();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for pair in sorted {
        if let Some((first, count)) = ranges.last_mut()
            && *first + *count == pair
        {
            *count += 1;
        } else {
            ranges.push((pair, 1));
        }
    }
    ranges
}

/// All spans have ended, immediately before Close. Resolving at each
/// pipeline switch inserted a GPU resolve between consecutive draws.
/// Batch the owned query ranges once at list end, preserving every sample.
pub(crate) fn resolve(list: &ID3D12GraphicsCommandList) {
    if !on() { return; }
    let meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_ref() else { return };
    let Some(pairs) = m.slots.owners.get(&(list.as_raw() as usize)) else { return };
    for (first, count) in resolve_ranges(pairs) {
        // SAFETY: all these queries ended in this open list, their slots
        // remain exclusively owned, and the readback allocation covers them.
        unsafe {
            list.ResolveQueryData(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, first * 2, count * 2, &m.back, u64::from(first) * 16);
        }
    }
}

/// Whether the card's time is also measured pipeline by pipeline inside the
/// title's lists (`VICTORY_CARD_METER_PIPELINES=1`; off by default: two
/// more queries and a resolve at every change of pipeline).
pub(crate) fn pipelines() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var_os("VICTORY_CARD_METER_PIPELINES").is_some_and(|v| v == "1"))
}

/// The pipeline `name` is bound on `list` here: the first timestamp of a
/// pair that [`end`] closes where the next pipeline is bound or the list
/// ends. What the card does between the two (the draws or dispatches of
/// that pipeline, and what the layer records around them) is that
/// pipeline's time in the table.
pub(crate) fn begin_named(list: &ID3D12GraphicsCommandList, name: &str) -> Span {
    let span = begin(list, Kind::Pipeline);
    if span.0 != u32::MAX {
        let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(m)) = meter.as_mut() {
            m.names.insert(span.0, name.to_owned());
        }
    }
    span
}

/// [`end`] for one of the title's lists, with what it mostly is: the
/// pipelines it binds (`names`, in order, as the list keeps them). Every
/// 256 frames the card's time is logged by that name: which of the title's
/// passes the card's time goes to, in a run like any other (the timing run
/// that names every command sends each list alone and needs the
/// device-removed notes).
pub(crate) fn end_named(list: &ID3D12GraphicsCommandList, span: Span, names: &std::collections::BTreeSet<String>) {
    if span.0 == u32::MAX {
        return;
    }
    end(list, span);
    let name = name_of(names);
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(m)) = meter.as_mut() {
        m.names.insert(span.0, name);
    }
}

/// A list's name in the table: how many pipelines it binds and the first
/// two of them (the set is in the order of the names, so a pass has the
/// same name every frame).
fn name_of(names: &std::collections::BTreeSet<String>) -> String {
    let short = |n: &String| n.chars().take(60).collect::<String>();
    let mut first = names.iter();
    match (first.next(), first.next()) {
        (None, _) => "no pipeline (copies, clears, barriers)".to_string(),
        (Some(a), None) => format!("1 pipeline: {}", short(a)),
        (Some(a), Some(b)) => format!("{} pipelines: {} / {}", names.len(), short(a), short(b)),
    }
}

/// Microseconds between two timestamps of a clock of `frequency` ticks a
/// second; 0 if the second is not after the first (a pair the card has not
/// written, or a list that never ran).
fn micros(begin: u64, end: u64, frequency: u64) -> u64 {
    if end <= begin || frequency == 0 {
        return 0;
    }
    ((end - begin) as u128 * 1_000_000 / frequency as u128).min(10_000_000) as u64
}

/// Called only at the same completion/discard boundary that permits resetting
/// a command allocator. A retained list may execute repeatedly; its slots stay
/// exclusive until this boundary, including when it was never submitted.
pub(crate) fn reset_list(list: &ID3D12GraphicsCommandList) {
    if !on() {
        return;
    }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_mut() else {
        return;
    };
    let Some(pairs) = m.slots.owners.remove(&(list.as_raw() as usize)) else { return };
    for (pair, kind) in pairs {
        m.slots.free.push(pair);
        let name = m.names.remove(&pair);
        // SAFETY: the pair's sixteen bytes of the mapped read-back buffer;
        // the owner has completed its GPU work or discarded the recording.
        let (begin, end) = unsafe {
            let p = (m.mapped as *const u64).add(pair as usize * 2);
            (p.read_volatile(), p.add(1).read_volatile())
        };
        if std::mem::replace(&mut m.seen[pair as usize], (begin, end)) == (begin, end) {
            continue;
        }
        let us = micros(begin, end, m.frequency);
        match kind {
            Kind::Sync => {
                TOTALS[0].fetch_add(us, Relaxed);
                TOTALS[1].fetch_add(1, Relaxed);
            }
            Kind::Check => {
                TOTALS[2].fetch_add(us, Relaxed);
                TOTALS[3].fetch_add(1, Relaxed);
            }
            Kind::Lists => {
                TOTALS[4].fetch_add(us, Relaxed);
                TOTALS[5].fetch_add(1, Relaxed);
                if let Some(name) = name {
                    let e = m.by_name.entry(name).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += us;
                }
            }
            Kind::Pipeline => {
                if let Some(name) = name {
                    let e = m.by_pipeline.entry(name).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += us;
                }
            }
        }
    }
}

/// Reports samples collected at safe command-list reset boundaries.
pub(crate) fn collect() {
    if !on() { return; }
    let mut meter = METER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(m)) = meter.as_mut() else { return };
    m.frames += 1;
    if m.frames >= 256 {
        let skipped = std::mem::take(&mut m.slots.skipped);
        if skipped != 0 {
            tracing::warn!(skipped, "GPU timing capacity exhausted: these measurements were omitted, no draws omitted");
        }
        let frames = m.frames as f64;
        let mut table: Vec<(String, (u64, u64))> = m.by_name.drain().collect();
        table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
        let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
        tracing::info!(
            "card time of the title's lists by what they bind, per frame over {} frames: {:.1} ms in {:.0} lists of {} kinds; the largest follow",
            m.frames,
            all as f64 / 1e3 / frames,
            table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
            table.len()
        );
        for (name, (n, us)) in table.into_iter().take(24) {
            tracing::info!("  card {:6.2} ms a frame in {:5.1} lists: {name}", us as f64 / 1e3 / frames, n as f64 / frames);
        }
        if !m.by_pipeline.is_empty() {
            let mut table: Vec<(String, (u64, u64))> = m.by_pipeline.drain().collect();
            table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
            let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
            tracing::info!(
                "card time by pipeline (from where it is bound to where the next is), per frame over {} frames: {:.1} ms in {:.0} bindings of {} pipelines; the largest follow",
                m.frames,
                all as f64 / 1e3 / frames,
                table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                table.len()
            );
            for (name, (n, us)) in table.into_iter().take(48) {
                tracing::info!(
                    "  pipeline {:6.2} ms a frame in {:6.1} bindings ({:7.1} us each): {name}",
                    us as f64 / 1e3 / frames,
                    n as f64 / frames,
                    us as f64 / n.max(1) as f64
                );
            }
        }
        m.frames = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_resolves_cover_owned_queries_without_crossing_other_recordings() {
        let pairs = [(5, Kind::Lists), (2, Kind::Pipeline), (1, Kind::Pipeline), (4, Kind::Pipeline)];
        assert_eq!(resolve_ranges(&pairs), [(1, 2), (4, 2)]);
        assert_eq!(resolve_ranges(&[]), []);
        assert_eq!(resolve_ranges(&[(PAIRS - 1, Kind::Check)]), [(PAIRS - 1, 1)]);
    }

    #[test]
    fn batched_timestamps_are_resolved_before_completed_list_reset() {
        if !on() || !pipelines() { return; }
        let Some(host) = crate::host::host() else { return };
        let list = host.new_list().expect("timestamp test list");
        list.used_pipeline("timestamp fixture A");
        list.used_pipeline("timestamp fixture B");
        list.close();
        let pairs: Vec<u32> = {
            let meter = METER.lock().unwrap_or_else(|e| e.into_inner());
            let m = meter.as_ref().and_then(Option::as_ref).expect("meter");
            m.slots.owners[&(list.list.as_raw() as usize)].iter().map(|&(pair, _)| pair).collect()
        };
        assert!(pairs.len() >= 3, "include list and both pipeline spans");
        host.execute(&[&list]);
        list.reset();
        let meter = METER.lock().unwrap_or_else(|e| e.into_inner());
        let m = meter.as_ref().and_then(Option::as_ref).expect("meter");
        for pair in pairs {
            let (begin, end) = m.seen[pair as usize];
            assert!(begin > 0 && end >= begin, "GPU must resolve every ended span before reuse");
        }
    }

    #[test]
    fn recorded_query_slots_are_exclusive_until_their_owner_is_reset() {
        let mut slots = Slots::new(3);
        let a = slots.take(100, Kind::Lists).unwrap();
        let b = slots.take(100, Kind::Pipeline).unwrap();
        let c = slots.take(200, Kind::Check).unwrap();
        assert_ne!(a, b);
        assert_ne!(b, c);
        for _ in 0..1000 { assert!(slots.take(300, Kind::Sync).is_none()); }
        assert_eq!(slots.skipped, 1000);
        let released = slots.owners.remove(&100).unwrap();
        assert_eq!(released.len(), 2);
        for (pair, _) in released { slots.free.push(pair); }
        let next = slots.take(300, Kind::Sync).unwrap();
        assert!(next == a || next == b);
        assert_eq!(slots.owners[&200][0].0, c, "another owner remains exclusive");
        assert!(slots.owners.remove(&100).is_none(), "reset cannot free a slot twice");
    }

    #[test]
    fn a_list_is_named_by_the_pipelines_it_binds() {
        let mut names = std::collections::BTreeSet::new();
        assert_eq!(name_of(&names), "no pipeline (copies, clears, barriers)");
        names.insert("compute CS_Blur".to_string());
        assert_eq!(name_of(&names), "1 pipeline: compute CS_Blur");
        names.insert("mesh VS_A, pixel PS_B".to_string());
        names.insert("a".repeat(100));
        assert_eq!(name_of(&names), format!("3 pipelines: {} / compute CS_Blur", "a".repeat(60)));
    }

    #[test]
    fn a_pairs_length_is_in_microseconds_of_the_queues_clock() {
        assert_eq!(micros(1_000, 11_000, 10_000_000), 1_000);
        assert_eq!(micros(0, 25_000_000, 25_000_000), 1_000_000);
        // Not written, or the wrong way round: nothing.
        assert_eq!(micros(5, 5, 1_000), 0);
        assert_eq!(micros(9, 5, 1_000), 0);
        assert_eq!(micros(1, 2, 0), 0);
        // A stale second stamp from the ring's last round cannot add hours.
        assert_eq!(micros(1, u64::MAX, 1), 10_000_000);
    }
}
