# Present lifetime repair (2026-12-05)

## Evidence and scope

The local Test 59 run first reported `DXGI_ERROR_DEVICE_REMOVED` while
creating shared backing, then reported `DXGI_ERROR_DEVICE_RESET` as the
device removal reason. Repeated smaller/fallback allocations cannot recover
a removed D3D12 device. The run did not enable DRED, so it does not identify
the original invalid GPU operation. Memory pressure remains a separate issue.

A title-free hardware test exposed a concrete lifetime violation in the
existing present path. With the D3D12 debug layer enabled, the original
`host::packed_present_tests::packed_float_single_planes_are_presented`
terminated on its first swap-chain format change. The local debugger captured
execution error 921, `OBJECT_DELETED_WHILE_STILL_IN_USE`, during final release
of a resource inside `IDXGISwapChain::ResizeBuffers`. The Rust caller was
`Host::present_placed`. This reproduces a real defect independently of the
game; it does not establish that this was the first fault in Test 59.

## Ownership and ordering

The call chain is `present_planes` -> `present_placed` -> internal drawing
submission -> DXGI `Present`. The submission fence precedes DXGI's queued
present work. `settle_now` retires title submissions and is a no-op when
late submission is disabled. Even a synchronous drawing submission does not
cover GPU operations enqueued by the subsequent DXGI call.

Before resizing, the presenter now joins its CPU present worker, retires
existing title flights, signals a fresh fence after the last present, and
waits for that marker. If a dedicated present queue is selected, both queues
are drained before releasing back buffers or replacing stand-in textures.
The extra wait occurs on size/format changes, not on every frame. A failed
marker or removed-device fence is fatal rather than permission to release
in-flight resources.

Compositor replacement also follows retirement. Previously a format change
could build a new compositor before resizing, immediately discard it after
resizing, and build it again. The replacement is now created once, after
the old work completes. Shader translation, texture formats, image quality
and the protected gameplay profile are unchanged.

Allocation paths now latch the first terminal device HRESULT and stop
shared-buffer/sparse-window fallbacks after device loss. Out-of-memory and
unsupported-allocation failures remain eligible for their existing fallback.
The latch does not call the fatal reporter while allocation locks are held.
Release builds can explicitly request the existing page-fault-only DRED
mode with `VICTORY_D3D12_DRED=faults`; this is not enabled automatically.

## Validation

The initial repaired hardware test passed all five format transitions and
checked 5,120 RGBA8/FP16 pixels against the same expected values under the
D3D12 debug layer. The regression test now repeats that sequence ten times
and also checks remaining validation messages. All 50 frames and 51,200
pixels passed separately on the main queue, on the dedicated present queue,
and with GPU-based validation enabled. Logs, debugger captures,
executables and title files remain outside the repository.

The diagnostics library run (D3D12 debug enabled, modern local DXC) reported
1,236 passed, 74 ignored and one failed. The failure is the existing
`timeline::report::tests::real_waits_are_recorded_with_who_ended_them` stack
symbol assertion in the fast build configured without debug symbols; the
same check passed separately in the earlier symbol-bearing baseline build.
The existing `compose::tests::bgrx_plane_selects_a_typed_view` check was
excluded: it expects an sRGB view, whereas the unchanged production function
deliberately selects UNORM to preserve encoded display-plane bytes. These
limitations are not a fully green library suite, and neither test was
silenced or changed to obtain a passing result.

Game crash freedom, FPS improvement and RAM/VRAM limits require a later
controlled run. They are not established by the synthetic regression test
or a successful build. The preserved Test 58 executable remains separate.
