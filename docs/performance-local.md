# Local performance audit (2026-12-05)

Hardware: Core i7-13700H (14 cores, 20 logical processors), RTX 4050 Laptop,
16 GiB system RAM. Tests run locally, without starting a title. Builds use
Rust 1.98.1, `--release --locked --offline`, fat LTO and one codegen unit.
The restored Test 58 executable and its populated runtime cache are retained
outside this source repository.

## Evidence and scope

The existing Test 58 log has CPU preparation stalls as well as GPU work.
For example, the 06:37:58 UTC interval reports 46.6 ms preparing, 13.6 ms
refreshing buffers, 6.9 ms preparing card copies, and 24.2 ms after sending
lists. This interval is not a whole-run median or a controlled FPS comparison.
The older GPU profile reports substantial title-list time too; it does not
prove a Rust helper alone can make the complete game 5–10 times faster.

Relevant call paths:

* Queue submissions: `queue/behind.rs` -> `host.rs` submission preparation
  -> `Batch` -> `shadow.rs` -> `watch.rs`. Heap-record readiness is coordinated
  through `heap_marks.rs` and `descriptor.rs::sync_heaps`.
* Texture/buffer storage: resource creation -> `pool.rs::take_from` ->
  `Pool::cut`, then resource ownership and fence-qualified retirement.
  `residency.rs` and host pressure sweeps decide retention; a faster allocator
  must preserve the same placement and lifetime rules.
* Physical views: `host.rs::read` -> `SoftViews::read` -> HLE `xmem::soft_read`
  -> the section window. Ordinary host-memory microbenchmarks do not reproduce
  the title's remapping or contention on these tables.
* Pipelines: `pipeline.rs` -> shader cache/translator -> host PSO/library.
  Restoring a populated library fixed the preceding cold-cache collapse;
  deleting that cache is not a performance test.

## New allocator change

`Pool::cut` previously allocated an index vector and stable-sorted every
block on each allocation. Its fallback allocated and sorted another vector.
`block_with_room` now finds the fullest eligible fitting block in one scan,
and tracks the oldest fitting fallback during that scan. Ties still select
the lowest original index. Only the selected free range is modified.

No resource copies, quality settings, readiness fences or lifetime holds
are removed. A test compares placements, remaining free ranges and byte
accounting against the original algorithm over fragmented pools, removed
blocks, alignment requirements and different completion boundaries.

The same-binary benchmark alternates implementations, discards warm-up
rounds, and reports medians. It includes small pools, many fitting blocks,
fragmentation and the unripe fallback. The separate pre-change executable
and its initial measurements are retained locally as well.

Same-binary medians from the second local run (nanoseconds per allocation,
including returning the piece; 9 measured rounds of 10,000 operations):

| Workload | Blocks | Sorted baseline | New scan | Ratio |
|---|---:|---:|---:|---:|
| One reusable hole | 8 | 68.1 | 35.4 | 1.92x |
| Many fitting blocks | 8 | 48.0 | 28.4 | 1.69x |
| Fragmented | 8 | 293.2 | 247.1 | 1.19x |
| Unripe fallback | 8 | 86.8 | 32.0 | 2.71x |
| One reusable hole | 64 | 730.7 | 82.9 | 8.81x |
| Many fitting blocks | 64 | 799.8 | 52.7 | 15.19x |
| Fragmented | 64 | 2279.8 | 1398.2 | 1.63x |
| Unripe fallback | 64 | 1010.5 | 90.4 | 11.18x |
| One reusable hole | 512 | 4278.0 | 426.1 | 10.04x |
| Many fitting blocks | 512 | 6698.2 | 301.7 | 22.20x |
| Fragmented | 512 | 15071.5 | 11920.6 | 1.26x |
| Unripe fallback | 512 | 8545.1 | 505.6 | 16.90x |

These are allocator timings, not frame-time improvements. The 512-block case
is a scaling stress test, not a measured live pool size. The first same-binary
run also improved every case; it measured 7.96x/12.30x/1.73x/10.95x at 64 blocks.

## Refresh filtering experiment

`sift_indexed` and `sift_spans` previously allocated one atomic byte per
candidate. The experiment publishes a 64-bit keep mask per 64 candidates.
It reduces scratch storage by up to 8 times and publishes once per chunk;
the parallel join still finishes before stable compaction. All-clean,
partly dirty, all-dirty and partial final chunks are compared with both
the original byte flags and a sequential reference. The boundary correctness
test passed, but the first timing experiment regressed large dirty workloads
by about 6-7 percent. A repeat was mostly near parity with some small gains;
there is no dependable improvement across runs. Both production
functions were restored byte for byte. The mask implementation remains
test-only to preserve a reproducible record of the rejected experiment.

## Descriptor retirement lookups

`host.rs` calls `descriptor::reclaim_released_records` in its once-per-second
sweep. Each heap then scans its atomic record keys while holding its buffer
sweep lock. Previously every nonempty slot used the default general-purpose
hash to query the set of dead descriptor generations. These keys are internal
index/generation pairs, so `ReleasedRecordSet` now uses the existing
`AddressHash` used for internal draw-state keys. Equality checks, slot locks,
generation rechecks, retirement boundaries and busy-slot retries are unchanged.
This improves the lookup part, not GPU resource destruction or every frame.

The integrated release benchmark alternates both sets over 1,048,576 atomic
slots, verifies the same matching-slot checksum, and takes 17 measured rounds:

| Nonempty slots | Dead keys | Default scan | Internal-key scan | Ratio |
|---|---:|---:|---:|---:|
| All | 1 | 5.941 ms | 1.214 ms | 4.89x |
| All | 32 | 6.751 ms | 1.943 ms | 3.47x |
| All | 1024 | 6.753 ms | 1.982 ms | 3.41x |
| One in 8 | 32 | 0.955 ms | 0.458 ms | 2.09x |
| One in 64 | 32 | 0.473 ms | 0.326 ms | 1.45x |

An independently compiled prototype also improved every case, including
3.48-4.57x for dense slots, while a release compile was running. The table
above uses the integrated benchmark with no compiler running. Neither set
of timings is a live-game profile or evidence that this is the principal
remaining FPS bottleneck.

## Repeat measurements

Build the test executable (does not launch a title):

```powershell
cargo test --release -p victory-gpu --lib --no-run --locked --offline
```

Pass the printed test executable path to the runner. Logs and machine metadata
are written outside the repository; every selected test must actually run.

```powershell
.\scripts\bench-cpu.ps1 -TestExe 'D:\build\release\deps\victory_gpu-HASH.exe'
```

The runner also measures write-watch refreshes, memory snapshots, helper
wake-up costs, descriptor partitions, draw state, copy planning, card-record
bookkeeping and texture checks. Several A/B benchmarks in these areas already
existed in the imported baseline: their reported gains are **not new changes**.
In particular, the pressure-sweep benchmark sometimes reports zero nanoseconds
for a transfer of ownership; those values cannot support a finite speedup.

## Validation status

The initial format suite passed: 85 passed, 7 ignored. The synthetic shader
metadata replacement passed its targeted test. Asset-policy verification
passed before the initial upload. Performance changes require their own
correctness checks and repeated measurements before being reported as verified.
The allocator suite subsequently passed 37 tests (5 ignored), including
the new 30,720-allocation reference comparison. Buffer refresh consistency
and mask boundary checks passed. The eleven selected CPU benchmarks completed
in separate processes, including a Windows PowerShell 5 run of the runner.

The final GPU library suite passed **1,164 tests, 0 failed, 71 ignored**.
One earlier run failed the existing PSO-switching test because the installed
Windows SDK 19041 compiler cannot compile its `cs_6_6` fixture. Supplying the
already-installed modern compiler DLLs with a separate local PC `dxc.exe`
resolved that failure, including on the pre-change test binary. Set
`VICTORY_PC_DXC` to an SM 6.6-capable PC command-line compiler when reproducing
the suite; `VICTORY_DXC` names the runtime compiler DLL or its directory.
No SDK installation was modified or downloaded.

The separate shader structurisation benchmark measured 25.550 us unmasked,
12.932 us with short masked runs, and 51.546 us with long masked runs per
synthetic program. These are baselines; no shader-translator speedup is claimed.

The Test 58 tail also reports 5,714 MiB of host copies, 5,144 MiB classified
as Arc-held window backing, and only 375 MiB of free physical memory. This
remains an unresolved performance risk. `Arc` counts alone do not prove a
leak: `BufferSweep`, recorded lists and descriptor ownership can all retain
live resources. Dropping those owners without proving GPU retirement would
risk missing geometry or device loss. The allocator change does not resolve
that ownership problem or establish the requested host-memory limits.

Game FPS, graphics equality, city stability, and the RAM/VRAM thresholds
remain unverified for a newly built executable until a controlled gameplay
run is available. Synthetic code-path timings do not substitute for that run.
