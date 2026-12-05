# Local JustCity stability patch

Base: [JustCity 94454762](https://github.com/JustNowaa/JustCity/tree/94454762fff27fc122212af75cf551e9293755ed).
Local commit: e76a1de. GPL-3.0-or-later; retain the upstream authors' copyright and licence notices.
This patch contains source changes only, no title files or fixtures.

Selected page-buffer/hot-page/page-map tests, three hardware tile checks,
50-frame / 51,200-pixel present readback and isolated loss-latch/classifier checks passed locally.
Two stock test compilation errors and two error-921 reproductions were found before repair;
the tile error was premature teardown in the test fixture, not proof of a runtime tile-manager bug.
Release rebuild and its synthetic/DryRun verification are handled by finish-test60.ps1.
Gameplay stability, FPS and memory thresholds remain unverified. Pipeline warm-up is incomplete.

Apply only to the pinned base, using git apply --unidiff-zero.

```diff
diff --git a/crates/darner-gpu/src/host.rs b/crates/darner-gpu/src/host.rs
index e71db4a..0b9d4d4 100644
--- a/crates/darner-gpu/src/host.rs
+++ b/crates/darner-gpu/src/host.rs
@@ -1579,0 +1580,105 @@ fn private_bytes() -> u64 {
+/// First terminal device failure, shared by all allocation entry points.
+struct DeviceFailure {
+    code: i32,
+    operation: String,
+}
+
+static DEVICE_FAILURE: OnceLock<DeviceFailure> = OnceLock::new();
+
+pub(crate) fn device_is_lost() -> bool { DEVICE_FAILURE.get().is_some() }
+
+/// A lost device cannot recover through a smaller or CPU-visible allocation.
+/// Latch the first operation and stop fallback creation. Allocation callers
+/// may hold Shadow/descriptor locks: the existing relay/present failure path
+/// reports DRED after they return, rather than deadlocking on those locks here.
+pub(crate) fn note_device_error(error: &windows::core::Error, operation: &str) -> bool {
+    if !terminal_device_error(error.code().0) { return false; }
+    if DEVICE_FAILURE.set(DeviceFailure { code: error.code().0, operation: operation.to_owned() }).is_ok() {
+        tracing::error!(error = %error, operation, "GPU device lost: allocation fallbacks stopped; first failure preserved");
+        // This query does not take allocation/submission locks. Preserve the
+        // removal reason even when the title subsequently loops on uploads
+        // and never reaches the usual relay/present failure reporter.
+        if let Some(host) = host_made() {
+            // SAFETY: a read-only query of the host device, also after loss.
+            let reason = unsafe { host.device.GetDeviceRemovedReason() };
+            tracing::error!(reason = ?reason, "first allocation failure: device removal reason");
+            if reason.is_err() && dred_faults() {
+                log_first_page_fault(&host.device);
+            }
+        }
+    }
+    true
+}
+
+fn terminal_device_error(code: i32) -> bool {
+    matches!(code as u32, 0x887a_0005 | 0x887a_0006 | 0x887a_0007 | 0x887a_0020)
+}
+
+/// Capture runtime-owned fault data without taking Shadow, descriptor,
+/// submission or pipeline locks held by an allocation caller. The fuller
+/// report remains on the ordinary fence/present failure path.
+fn log_first_page_fault(device: &ID3D12Device) {
+    let Ok(dred) = device.cast::<ID3D12DeviceRemovedExtendedData1>() else { return; };
+    // SAFETY: DRED owns these lists while the device lives; this function
+    // only reads them, with a bounded walk, after actual device removal.
+    unsafe {
+        match dred.GetPageFaultAllocationOutput1() {
+            Ok(fault) => {
+                tracing::error!(page_fault_va = format_args!("{:#x}", fault.PageFaultVA), "first device failure: page-fault data");
+                for (category, mut node) in [("existing", fault.pHeadExistingAllocationNode), ("freed", fault.pHeadRecentFreedAllocationNode)] {
+                    for _ in 0..8 {
+                        let Some(allocation) = node.as_ref() else { break; };
+                        let name = if allocation.ObjectNameW.is_null() { "unnamed".to_owned() }
+                            else { allocation.ObjectNameW.to_string().unwrap_or_default() };
+                        tracing::error!(category, allocation = %name, "first device failure: fault allocation");
+                        node = allocation.pNext;
+                    }
+                }
+            }
+            Err(error) => tracing::error!(%error, "first device failure: page-fault data unavailable"),
+        }
+    }
+}
+
+#[cfg(test)]
+mod terminal_device_error_tests {
+    /// The latch is process-wide: deliberately poison only an isolated
+    /// synthetic test process, never a device running a title or the suite.
+    #[test]
+    #[ignore = "isolated process: simulates device loss; no real GPU reset"]
+    fn a_lost_device_does_not_retry_upload_or_shared_allocations() {
+        use super::*;
+        let host = host().expect("requires a host D3D12 device");
+        let error = windows::core::Error::from_hresult(windows::core::HRESULT(0x887a_0005u32 as i32));
+        let made: [u64; 6] = std::array::from_fn(|i| MADE[i].load(Ordering::Relaxed));
+        assert!(note_device_error(&error, "synthetic allocation failure guard check"));
+        for _ in 0..1024 {
+            assert!(host.upload_buffer(256 << 10).is_none());
+            assert!(host.upload_buffer_own(256 << 10).is_none());
+            let refused = host.try_upload_buffer_own(256 << 10).err().expect("must preserve the first error");
+            assert_eq!(refused.code(), error.code());
+            assert!(host.shared_buffer(256 << 10).is_none());
+            assert!(host.shared_buffer_now(256 << 10).is_none());
+            assert!(host.shared_buffer_own(256 << 10).is_none());
+            assert!(host.upload_buffer_maybe_wb(256 << 10, true).is_none());
+            assert!(host.writeback_upload_buffer(256 << 10).is_err());
+            assert!(host.read_back_buffer(256 << 10).is_none());
+            assert!(host.mapped_card_buffer(256 << 10, false).is_none());
+            assert!(host.uav_buffer(256 << 10).is_none());
+            assert!(host.uav_buffer_now(256 << 10).is_none());
+        }
+        let after: [u64; 6] = std::array::from_fn(|i| MADE[i].load(Ordering::Relaxed));
+        assert_eq!(after, made, "no backing allocation may be attempted after device loss");
+    }
+
+    #[test]
+    fn lost_device_is_terminal_but_memory_pressure_and_unsupported_allocations_can_fall_back() {
+        for code in [0x887a_0005u32, 0x887a_0006, 0x887a_0007, 0x887a_0020] {
+            assert!(super::terminal_device_error(code as i32));
+        }
+        for code in [0u32, 0x8007_000e, 0x8007_0057, 0x887a_0004, 0x8000_4001] {
+            assert!(!super::terminal_device_error(code as i32));
+        }
+    }
+}
+
@@ -1603,0 +1709,3 @@ pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
+    if let Some(first) = DEVICE_FAILURE.get() {
+        text.push_str(&format!("; first device failure: {} ({:#010x})", first.operation, first.code as u32));
+    }
@@ -3495 +3603 @@ pub(crate) fn dred_faults() -> bool {
-        cfg!(feature = "diagnostics") && std::env::var_os("DARNER_D3D12_DRED").is_some_and(|v| v == "faults")
+        std::env::var_os("DARNER_D3D12_DRED").is_some_and(|v| v == "faults")
@@ -16930,0 +17039 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -17042,0 +17152 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -17051,0 +17162 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -17057,0 +17169 @@ impl Host {
+        if note_device_error(error, "creating upload buffer backing") { return; }
@@ -17062,0 +17175,3 @@ impl Host {
+        if let Some(failure) = DEVICE_FAILURE.get() {
+            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(failure.code)));
+        }
@@ -17160,0 +17276,3 @@ impl Host {
+        if let Some(failure) = DEVICE_FAILURE.get() {
+            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(failure.code)));
+        }
@@ -17223,0 +17342 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -17834,0 +17954,22 @@ pub const BUFFERS: u32 = 8;
+/// A fresh queue marker covers DXGI Present and UpdateTileMappings too,
+/// unlike the fence of the earlier drawing list. Call only at a resource
+/// replacement boundary after joining any CPU worker that submits to it.
+pub(crate) fn wait_queue_idle(device: &ID3D12Device, queue: &ID3D12CommandQueue) {
+    let wait = || -> windows::core::Result<()> {
+        // SAFETY: a new fence; a null event waits synchronously. Nothing
+        // owning resources is released before this marker is reached.
+        unsafe {
+            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
+            queue.Signal(&fence, 1)?;
+            fence.SetEventOnCompletion(1, HANDLE::default())?;
+            if !fence_reached(fence.GetCompletedValue(), 1) {
+                fail(format_args!("device removed while draining a resource's queue"));
+            }
+        }
+        Ok(())
+    };
+    if let Err(e) = wait() {
+        fail(format_args!("could not drain a queue before releasing resources: {e}"));
+    }
+}
+
@@ -19095,20 +19235,0 @@ impl Host {
-        if planes.is_some() && p.composer.as_ref().is_none_or(|c| c.format() != format) {
-            let made = if composer_aside_on() {
-                let Some(made) = composer_aside(format) else {
-                    drop(presentation);
-                    return self.present_planes(texture, state_u32, None, frame, video);
-                };
-                made
-            } else {
-                crate::compose::Composer::new(self, format).map_err(|e| e.to_string())
-            };
-            match made {
-                Ok(c) => p.composer = Some(c),
-                Err(e) => {
-                    tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
-                    // The mutex goes back first: the fallback present locks it again.
-                    drop(presentation);
-                    return self.present_planes(texture, state_u32, None, frame, video);
-                }
-            }
-        }
@@ -19118,0 +19240,4 @@ impl Host {
+            wait_queue_idle(&self.device, &self.queue);
+            if let Some(own) = &p.own {
+                wait_queue_idle(&self.device, &own.queue);
+            }
@@ -19151,2 +19276,11 @@ impl Host {
-        if planes.is_some() && p.composer.is_none() {
-            match crate::compose::Composer::new(self, format) {
+        if planes.is_some() && p.composer.as_ref().is_none_or(|c| c.format() != format) {
+            let made = if composer_aside_on() {
+                let Some(made) = composer_aside(format) else {
+                    drop(presentation);
+                    return self.present_planes(texture, state_u32, None, frame, video);
+                };
+                made
+            } else {
+                crate::compose::Composer::new(self, format).map_err(|e| e.to_string())
+            };
+            match made {
@@ -20031,0 +20166,2 @@ mod packed_present_tests {
+        .cycle()
+        .take(50)
@@ -20075 +20211,2 @@ mod packed_present_tests {
-        eprintln!("checked {checked} RGBA8 or FP16 pixels across five swap chain frames");
+        assert_eq!(host.log_messages(), None, "present/resize validation errors");
+        eprintln!("checked {checked} RGBA8 or FP16 pixels across fifty swap chain frames");
@@ -20342,0 +20480 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -20353,0 +20492 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -20362,0 +20502 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -20418,0 +20559 @@ impl Host {
+                if note_device_error(&e, "creating shared buffer backing") { return None; }
@@ -20451,0 +20593 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -20526,0 +20669 @@ impl Host {
+        if device_is_lost() { return None; }
@@ -20538,0 +20682 @@ impl Host {
+        if device_is_lost() { return None; }
diff --git a/crates/darner-gpu/src/pagebuf.rs b/crates/darner-gpu/src/pagebuf.rs
index e1cc618..f2a5c6d 100644
--- a/crates/darner-gpu/src/pagebuf.rs
+++ b/crates/darner-gpu/src/pagebuf.rs
@@ -2916,0 +2917,3 @@ uint4 main(float4 position : SV_Position, nointerpolation uint4 word : WORD) : S
+        // UpdateTileMappings itself queues work referring to these resources.
+        // Finish it before the test frees neighbours to fragment the pool.
+        crate::host::wait_queue_idle(&host.device, host.queue());
diff --git a/crates/darner-gpu/src/pipeline/host.rs b/crates/darner-gpu/src/pipeline/host.rs
index f0fef75..11daed7 100644
--- a/crates/darner-gpu/src/pipeline/host.rs
+++ b/crates/darner-gpu/src/pipeline/host.rs
@@ -1812 +1812 @@ mod tests {
-                crate::draw::vrs_own_pass(list);
+                crate::draw::vrs_own_pass(&list);
@@ -2744 +2744 @@ mod tests {
-            crate::draw::vrs_own_pass(list);
+            crate::draw::vrs_own_pass(&list);
diff --git a/crates/darner-gpu/src/pool.rs b/crates/darner-gpu/src/pool.rs
index 42694f1..19a52ee 100644
--- a/crates/darner-gpu/src/pool.rs
+++ b/crates/darner-gpu/src/pool.rs
@@ -2700,0 +2701 @@ pub(crate) fn cpu_buffer(device: &ID3D12Device, kind: CpuBuffer, size: u64) -> O
+    if crate::host::device_is_lost() { return None; }
diff --git a/crates/darner-gpu/src/residency.rs b/crates/darner-gpu/src/residency.rs
index 906aea1..20abc26 100644
--- a/crates/darner-gpu/src/residency.rs
+++ b/crates/darner-gpu/src/residency.rs
@@ -183,0 +184 @@ pub(crate) fn allocation_error(error: &windows::core::Error) {
+    crate::host::note_device_error(error, "allocating GPU memory");
```
