//! WDDM hardware GPU scheduling (HWS) for the NVIDIA personality (`NvUmd` != 0).
//!
//! NVIDIA's UMDs (D3D11 and CUDA) create their contexts with
//! `D3DKMTCreateContextVirtual(HwQueueSupported | DisableGpuTimeout)` and then
//! `D3DKMTCreateHwQueue` on that context, which dxgkrnl accepts only when the
//! adapter has HWS enabled. NVIDIA's own 610.88 KMD gets there by asking
//! `DxgkCbQueryFeatureSupport(DXGK_FEATURE_HWSCH, STABLE)` at StartDevice and by
//! registering the WDDM 2.7 context-based scheduling DDIs (`CreateContext` +
//! `CreateHwQueue`, `SuspendContext`, `SetSchedulingLogBuffer`, ...), not the
//! `CreateHwContext` family.
//!
//! Everything here is argument-only so the arithmetic is host-tested; the DDI
//! glue lives in `kmd_render/src/ddi/hws.rs`.

/// `DXGK_FEATURE_HWSCH` (`d3dukmdt.h`, `DXGK_FEATURE_ID` 0).
pub const FEATURE_HWSCH: i32 = 0;
/// `DXGK_FEATURE_SUPPORT_STABLE`: the support state NVIDIA's KMD reports.
pub const FEATURE_SUPPORT_STABLE: u32 = 2;

/// `DXGK_CREATECONTEXTFLAGS.VirtualAddressing` (bit 2).
pub const CONTEXT_FLAG_VIRTUAL_ADDRESSING: u32 = 1 << 2;
/// `DXGK_CREATECONTEXTFLAGS.HwQueueSupported` (bit 4).
pub const CONTEXT_FLAG_HW_QUEUE_SUPPORTED: u32 = 1 << 4;

/// The `DXGK_CONTEXTINFO` NVIDIA's 610.88 KMD returns from `DxgkDdiCreateContext`
/// for an NVDA-private HW-queue context (captured on an RTX 5090).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvdaContextInfo {
    pub dma_buffer_size: u32,
    pub dma_buffer_segment_set: u32,
    pub dma_buffer_private_data_size: u32,
    /// `DXGK_CONTEXTINFO_CAPS.Value`: `NoPatchingRequired | DriverManagesResidency`.
    pub caps: u32,
}

pub const NVDA_CONTEXT_INFO: NvdaContextInfo = NvdaContextInfo {
    dma_buffer_size: 12_288,
    dma_buffer_segment_set: 0x1,
    dma_buffer_private_data_size: 4_512,
    caps: 0x3,
};

/// Whether the KMD-side `DXGK_CREATECONTEXTFLAGS` of a CreateContext describe a
/// HW-queue context in a GPU-VA process (both bits set; others are allowed).
pub const fn is_hw_queue_context(flags: u32) -> bool {
    let want = CONTEXT_FLAG_VIRTUAL_ADDRESSING | CONTEXT_FLAG_HW_QUEUE_SUPPORTED;
    flags & want == want
}

/// `DXGK_ENGINE_TYPE` values used by the NVIDIA topology.
pub const ENGINE_OTHER: u32 = 0;
pub const ENGINE_3D: u32 = 1;
pub const ENGINE_VIDEO_DECODE: u32 = 2;
pub const ENGINE_VIDEO_ENCODE: u32 = 3;
pub const ENGINE_COPY: u32 = 6;

/// `DXGK_NODEMETADATA_FLAGS.Value`: `ContextSchedulingSupported` (bit 0) with
/// `MaxInFlightHwQueueBuffers` in bits 16..32.
pub const fn node_flags(context_scheduling: bool, max_in_flight_hw_queue_buffers: u16) -> u32 {
    (context_scheduling as u32) | ((max_in_flight_hw_queue_buffers as u32) << 16)
}

/// One node of the NVIDIA personality's engine topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeDesc {
    pub engine_type: u32,
    pub flags: u32,
    /// `FriendlyName`, only for `DXGK_ENGINE_TYPE_OTHER` nodes (WDK: standard
    /// engines carry an empty name).
    pub name: &'static str,
}

const fn node(engine_type: u32) -> NodeDesc {
    NodeDesc {
        engine_type,
        flags: 0,
        name: "",
    }
}

const fn other(name: &'static str) -> NodeDesc {
    NodeDesc {
        engine_type: ENGINE_OTHER,
        flags: 0,
        name,
    }
}

/// The 16 nodes NVIDIA's 610.88 KMD reports from `DxgkDdiGetNodeMetadata`
/// (captured on an RTX 5090), all with `GpuMmuSupported = 1`. Only nodes 0 and 4
/// carry context scheduling; the UMDs query all 16 and the CUDA loader creates
/// its context on node 4.
pub const NVIDIA_NODES: [NodeDesc; 16] = [
    NodeDesc {
        engine_type: ENGINE_3D,
        flags: node_flags(true, 12),
        name: "",
    },
    node(ENGINE_VIDEO_DECODE),
    node(ENGINE_VIDEO_DECODE),
    node(ENGINE_COPY),
    NodeDesc {
        engine_type: ENGINE_COPY,
        flags: node_flags(true, 32),
        name: "",
    },
    other("Security"),
    node(ENGINE_VIDEO_ENCODE),
    node(ENGINE_VIDEO_ENCODE),
    node(ENGINE_VIDEO_ENCODE),
    other("OFA_0"),
    other("JPEG_Decode_3"),
    other("VR"),
    node(ENGINE_COPY),
    node(ENGINE_COPY),
    node(ENGINE_COPY),
    node(ENGINE_COPY),
];

/// The node's description, or `None` past the 16th.
pub const fn nvidia_node(node_ordinal: u32) -> Option<NodeDesc> {
    if (node_ordinal as usize) < NVIDIA_NODES.len() {
        Some(NVIDIA_NODES[node_ordinal as usize])
    } else {
        None
    }
}

/// Monitored-fence progress of one HW queue, as the KMD sees it.
///
/// `submitted` is the highest `HwQueueProgressFenceId` handed to
/// `SubmitCommandToHwQueue`; `signalled` is the highest value read back from the
/// progress-fence storage (which the UMD's DMA buffer writes on completion) that
/// dxgkrnl has been told about with `DXGK_INTERRUPT_MONITORED_FENCE_SIGNALED`.
/// Fence values are 64-bit and monotonic per queue, so plain comparisons hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub submitted: u64,
    pub signalled: u64,
}

impl Progress {
    /// A queue whose storage currently reads `initial`: nothing is owed for it.
    pub const fn starting_at(initial: u64) -> Self {
        Self {
            submitted: initial,
            signalled: initial,
        }
    }

    /// Record a submission. A smaller id than one already seen is ignored (the
    /// fence never goes backwards).
    pub fn note_submit(&mut self, fence_id: u64) {
        if fence_id > self.submitted {
            self.submitted = fence_id;
        }
    }

    /// Feed one read of the storage. `true` = the value moved past what dxgkrnl
    /// was last told, so a `MONITORED_FENCE_SIGNALED` is owed for this node.
    pub fn observe(&mut self, value: u64) -> bool {
        if value > self.signalled {
            self.signalled = value;
            if value > self.submitted {
                // A value the KMD never saw submitted (a kernel-side signal, or a
                // submit racing this read): progress is progress.
                self.submitted = value;
            }
            true
        } else {
            false
        }
    }

    /// Work handed to the GPU whose completion has not been observed yet.
    pub const fn outstanding(&self) -> bool {
        self.submitted > self.signalled
    }
}

/// The interim progress poll's period, in 100 ns units: 1 ms while it is
/// recently productive.
pub const POLL_PERIOD_100NS: i64 = 10_000;
/// The period once [`POLL_SLOW_AFTER`] consecutive ticks saw outstanding work
/// but no progress (a long dispatch, or a UMD that never writes the fence):
/// 10 ms, so a stuck queue cannot keep a CPU busy at 1 kHz forever.
pub const POLL_SLOW_PERIOD_100NS: i64 = 100_000;
/// One second of fruitless 1 ms ticks.
pub const POLL_SLOW_AFTER: u32 = 1_000;

/// What the poll does after a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollNext {
    /// Nothing outstanding anywhere: do not re-arm (the next submit arms it).
    Stop,
    /// Re-arm with this relative (negative) due time in 100 ns units.
    Rearm(i64),
}

/// The decision after one tick. `idle_ticks` counts consecutive ticks that
/// found outstanding work and no progress (reset by any progress).
pub const fn poll_next(any_outstanding: bool, idle_ticks: u32) -> PollNext {
    if !any_outstanding {
        PollNext::Stop
    } else if idle_ticks >= POLL_SLOW_AFTER {
        PollNext::Rearm(-POLL_SLOW_PERIOD_100NS)
    } else {
        PollNext::Rearm(-POLL_PERIOD_100NS)
    }
}

/// [`poll_next`] with the event-driven completion path
/// (`native_completion`): `period_100ns` (positive) replaces the 1 ms period;
/// the 10 ms slow period after a fruitless second is kept, never shortening
/// a longer `period_100ns`. `poll_next_with(o, i, POLL_PERIOD_100NS) ==
/// poll_next(o, i)`.
pub const fn poll_next_with(any_outstanding: bool, idle_ticks: u32, period_100ns: i64) -> PollNext {
    if !any_outstanding {
        PollNext::Stop
    } else if idle_ticks >= POLL_SLOW_AFTER && period_100ns < POLL_SLOW_PERIOD_100NS {
        PollNext::Rearm(-POLL_SLOW_PERIOD_100NS)
    } else {
        PollNext::Rearm(-period_100ns)
    }
}

/// `DXGKARG_SETSCHEDULINGLOGBUFFER` sanity:a nonzero entry count needs a CPU
/// view to write through. (Zero entries with no buffer is accepted as "no log".)
pub const fn log_buffer_ok(number_of_entries: u32, cpu_va: u64) -> bool {
    number_of_entries == 0 || cpu_va != 0
}

/// A `DXGKARG_SUSPENDCONTEXT.contextSuspendFence` is monotonically increasing
/// per context; `true` when `new` is newer than the last one recorded.
pub const fn suspend_fence_newer(last: u64, new: u64) -> bool {
    new > last
}

// ── software HW queues (contexts without a native TSG) ───────────────────────────────────────

/// `DXGK_CREATECONTEXTFLAGS.SystemContext` (bit 0): dxgkrnl's system / paging context.
pub const CONTEXT_FLAG_SYSTEM: u32 = 1 << 0;
/// `DXGK_CREATECONTEXTFLAGS.GdiContext` (bit 1): the GDI / CDD context.
pub const CONTEXT_FLAG_GDI: u32 = 1 << 1;
/// `DXGK_CREATECONTEXTFLAGS.SystemProtectedContext` (bit 3).
pub const CONTEXT_FLAG_SYSTEM_PROTECTED: u32 = 1 << 3;

/// A context dxgkrnl created for itself: every DMA buffer submitted on it was
/// built by this KMD (BuildPagingBuffer, RenderKm/RenderGdi, Present), so its
/// private data is the KMD's own record, never UMD bytes.
pub const fn is_kernel_context(create_flags: u32) -> bool {
    create_flags & (CONTEXT_FLAG_SYSTEM | CONTEXT_FLAG_GDI | CONTEXT_FLAG_SYSTEM_PROTECTED) != 0
}

/// `DXGK_SUBMITCOMMANDFLAGS` bits that mark a kernel-built DMA buffer: `Paging`
/// (0), `Present` (1), `RedirectedPresent` (2), `Flip` (4), `FlipWithNoWait` (5).
/// `DXGKARG_SUBMITCOMMANDTOHWQUEUE.Flags` is zero for UMD-generated buffers.
pub const SUBMIT_FLAGS_KERNEL_BUILT: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5);

/// How many leading bytes of a software HW queue submission's private data the
/// UMD wrote, as the `DmaBufferUmdPrivateDataSize` the legacy
/// `SubmitCommandVirtual` path is handed. A HW-queue submission has no UMD/KMD
/// split of its own: the buffer is either the UMD's (`pfnSubmitToHwQueueCb`) or
/// the KMD's (a kernel submission). Kernel contexts and kernel-built buffers are
/// all KMD bytes (0); anything else is treated as UMD bytes end to end, so the
/// KMD-only decoders (execution record, GDI job record) never read it.
pub const fn soft_submit_umd_private_size(
    kernel_context: bool,
    submit_flags: u32,
    private_size: u32,
) -> u32 {
    if kernel_context || submit_flags & SUBMIT_FLAGS_KERNEL_BUILT != 0 {
        0
    } else {
        private_size
    }
}

/// A `SignalMonitoredFence` request held for the next software-queue submission
/// of its context: write `value` to the fence at kernel CPU VA `cpu` once that
/// submission's work completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FenceWrite {
    pub cpu: u64,
    pub value: u64,
}

/// Merge a new `SignalMonitoredFence` into a context's single-entry stash.
/// Returns the new stash and a write that no longer fits (a different fence was
/// already held: it is written at once, as before deferral existed). The same
/// fence keeps the larger value: fence values only move forward.
pub const fn smf_stash_merge(
    held: Option<FenceWrite>,
    new: FenceWrite,
) -> (FenceWrite, Option<FenceWrite>) {
    match held {
        None => (new, None),
        Some(old) if old.cpu == new.cpu => {
            let value = if new.value > old.value { new.value } else { old.value };
            (FenceWrite { cpu: new.cpu, value }, None)
        }
        Some(old) => (new, Some(old)),
    }
}

/// The `Hws*` registry counter names `kmd_render/src/ddi/hws.rs` writes.
pub const COUNTERS: &[&str] = &[
    "NvHwsEn",
    "NvHwsQSt",
    "HwsCtxNv",
    "NvMfKickN",
    "NvMfKickOn",
    "HwsCtxNvFail",
    "HwsCtxBad",
    "HwsCtxSched",
    "HwsQueue",
    "HwsSoftQ",
    "HwsSoftSub",
    "HwsQueueFail",
    "HwsSubmit",
    "HwsSubmitFail",
    "HwsPrSub",
    "HwsPrDone",
    "HwsPrNow",
    "NvPrFenceOn",
    "HwsPrSmf",
    "HwsPrNoView",
    "HwsPrOwn",
    "HwsPrBusy",
    "HwsPrDirect",
    "HwsPrMerge",
    "HwsMfSig",
    "HwsPollTick",
    "HwsSuspend",
    "HwsResume",
    "HwsSusReal",
    "HwsSusNone",
    "HwsSusFail",
    "HwsSusErr",
    "HwsSusIrql",
    "HwsSusCopy",
    "HwsSusNow",
    "HwsResReal",
    "HwsResFail",
    "HwsResErr",
    "HwsSusAvgUs",
    "HwsSusMaxUs",
    "NvSuspendOn",
    "HwsSchedProp",
    "HwsPrioChg",
    "HwsBands",
    "HwsLogBuf",
    "HwsEngReset",
    "HwsSigHeld",
    "HwsEngResume",
    "HwsSmf",
    "HwsSmfKind",
    "HwsQFull",
    "HwsSoftLeg",
    "HwsSoftDone",
    "HwsSoftPurge",
    "HwsSoftAbn",
    "HwsSmfDefer",
    "HwsSmfEarly",
    "HwsSmfTaken",
    "HwsNatFault",
    "HwsNatHang",
    "HwsNatForce",
    "HwsNatRecov",
    "NvTdGateK",
    "HwsNatInval",
    "HwsNatInvSt",
    "HwsNatRstSt",
    "HwsNatUnsSt",
    "HwsNatCause",
    "HwsNatTdrF",
    "HwsEvScan",
    "HwsEvHit",
    "HwsEvMiss",
    "HwsSeenSub",
    "HwsSeenPoll",
    "HwsSeenEv",
    "HwsPollCov",
    "HwsLatUntimed",
    "HwsSubAvgNs",
    "HwsSubMaxNs",
    "HwsLatS0",
    "HwsLatS1",
    "HwsLatS2",
    "HwsLatS3",
    "HwsLatS4",
    "HwsLatS5",
    "HwsLatS6",
    "HwsLatS7",
    "HwsLatSAvg",
    "HwsLatSMax",
    "HwsLatP0",
    "HwsLatP1",
    "HwsLatP2",
    "HwsLatP3",
    "HwsLatP4",
    "HwsLatP5",
    "HwsLatP6",
    "HwsLatP7",
    "HwsLatPAvg",
    "HwsLatPMax",
    "HwsLatE0",
    "HwsLatE1",
    "HwsLatE2",
    "HwsLatE3",
    "HwsLatE4",
    "HwsLatE5",
    "HwsLatE6",
    "HwsLatE7",
    "HwsLatEAvg",
    "HwsLatEMax",
];

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    #[test]
    fn captured_context_info_and_flags() {
        assert_eq!(NVDA_CONTEXT_INFO.dma_buffer_size, 0x3000);
        assert_eq!(NVDA_CONTEXT_INFO.dma_buffer_private_data_size, 0x11a0);
        assert_eq!(NVDA_CONTEXT_INFO.caps, 0x3);
        // The UMD's D3DDDI 0x14 lands as KMD VirtualAddressing|HwQueueSupported.
        assert!(is_hw_queue_context(0x14));
        assert!(is_hw_queue_context(0x15));
        assert!(!is_hw_queue_context(0x10));
        assert!(!is_hw_queue_context(0x04));
        assert!(!is_hw_queue_context(0));
    }

    #[test]
    fn nvidia_topology_matches_the_capture() {
        assert_eq!(NVIDIA_NODES.len(), 16);
        assert_eq!(
            NVIDIA_NODES.len() as u32,
            crate::native_channel::HWS_NODE_COUNT
        );
        assert_eq!(nvidia_node(0).unwrap().flags, 0xc0001);
        assert_eq!(nvidia_node(4).unwrap().flags, 0x200001);
        let types: Vec<u32> = NVIDIA_NODES.iter().map(|n| n.engine_type).collect();
        assert_eq!(types, [1, 2, 2, 6, 6, 0, 3, 3, 3, 0, 0, 0, 6, 6, 6, 6]);
        let names: Vec<&str> = NVIDIA_NODES.iter().map(|n| n.name).collect();
        assert_eq!(names[5], "Security");
        assert_eq!(names[9], "OFA_0");
        assert_eq!(names[10], "JPEG_Decode_3");
        assert_eq!(names[11], "VR");
        for n in &NVIDIA_NODES {
            // FriendlyName is WCHAR[32] with a terminator; only OTHER nodes are named.
            assert!(n.name.len() < 32 && n.name.is_ascii());
            assert_eq!(n.name.is_empty(), n.engine_type != ENGINE_OTHER);
        }
        // Only the two scheduling nodes carry flags; they are the native-TSG nodes.
        for (i, n) in NVIDIA_NODES.iter().enumerate() {
            assert_eq!(n.flags != 0, crate::native_channel::hws_native_node(i as u32));
        }
        assert_eq!(nvidia_node(16), None);
    }

    #[test]
    fn progress_signals_only_forward_moves() {
        let mut p = Progress::starting_at(5);
        assert!(!p.outstanding());
        assert!(!p.observe(5));
        p.note_submit(6);
        p.note_submit(7);
        p.note_submit(3); // backwards id ignored
        assert_eq!(p.submitted, 7);
        assert!(p.outstanding());
        assert!(p.observe(6));
        assert!(p.outstanding());
        assert!(!p.observe(6));
        assert!(!p.observe(4)); // a stale read never re-signals
        assert!(p.observe(7));
        assert!(!p.outstanding());
        // A value beyond anything submitted still counts as progress.
        assert!(p.observe(9));
        assert_eq!(p.submitted, 9);
        assert!(!p.outstanding());
    }

    #[test]
    fn poll_stops_when_idle_and_slows_when_stuck() {
        assert_eq!(poll_next(false, 0), PollNext::Stop);
        assert_eq!(poll_next(false, 5_000), PollNext::Stop);
        assert_eq!(poll_next(true, 0), PollNext::Rearm(-10_000));
        assert_eq!(poll_next(true, POLL_SLOW_AFTER - 1), PollNext::Rearm(-10_000));
        assert_eq!(poll_next(true, POLL_SLOW_AFTER), PollNext::Rearm(-100_000));
        // Never faster than 1 ms.
        for idle in [0, 1, 999, 1000, u32::MAX] {
            if let PollNext::Rearm(due) = poll_next(true, idle) {
                assert!(due <= -POLL_PERIOD_100NS);
            }
        }
    }

    #[test]
    fn poll_with_a_period_matches_the_old_rule_at_1ms() {
        for o in [false, true] {
            for idle in [0, 1, POLL_SLOW_AFTER - 1, POLL_SLOW_AFTER, u32::MAX] {
                assert_eq!(poll_next_with(o, idle, POLL_PERIOD_100NS), poll_next(o, idle));
            }
        }
        // The covered period, and the stuck slow-down that never shortens it.
        assert_eq!(poll_next_with(true, 0, 40_000), PollNext::Rearm(-40_000));
        assert_eq!(poll_next_with(true, POLL_SLOW_AFTER, 40_000), PollNext::Rearm(-100_000));
        assert_eq!(poll_next_with(true, POLL_SLOW_AFTER, 200_000), PollNext::Rearm(-200_000));
        assert_eq!(poll_next_with(false, 0, 5_000), PollNext::Stop);
        assert_eq!(poll_next_with(true, 0, 5_000), PollNext::Rearm(-5_000));
    }

    #[test]
    fn log_buffer_and_suspend_fence_rules() {
        assert!(log_buffer_ok(0, 0));
        assert!(log_buffer_ok(64, 0x1000));
        assert!(!log_buffer_ok(64, 0));
        assert!(suspend_fence_newer(0, 1));
        assert!(!suspend_fence_newer(4, 4));
        assert!(!suspend_fence_newer(4, 3));
    }

    #[test]
    fn kernel_contexts_and_umd_private_split() {
        assert!(is_kernel_context(CONTEXT_FLAG_SYSTEM));
        assert!(is_kernel_context(CONTEXT_FLAG_GDI | CONTEXT_FLAG_HW_QUEUE_SUPPORTED));
        assert!(is_kernel_context(CONTEXT_FLAG_SYSTEM_PROTECTED));
        assert!(!is_kernel_context(0x14));
        assert!(!is_kernel_context(0));
        // Kernel context: always the KMD's private data.
        assert_eq!(soft_submit_umd_private_size(true, 0, 80), 0);
        // User context, UMD buffer (Flags 0): all UMD bytes.
        assert_eq!(soft_submit_umd_private_size(false, 0, 80), 80);
        // User context, kernel-built buffers.
        for bit in [0u32, 1, 2, 4, 5] {
            assert_eq!(soft_submit_umd_private_size(false, 1 << bit, 80), 0, "bit {bit}");
        }
        // NullRendering / ContextSwitch / Resubmission do not make a buffer the KMD's.
        for bit in [3u32, 6, 7, 8] {
            assert_eq!(soft_submit_umd_private_size(false, 1 << bit, 80), 80, "bit {bit}");
        }
    }

    #[test]
    fn smf_stash_keeps_one_fence_and_its_largest_value() {
        let a1 = FenceWrite { cpu: 0x1000, value: 1 };
        let a5 = FenceWrite { cpu: 0x1000, value: 5 };
        let b2 = FenceWrite { cpu: 0x2000, value: 2 };
        assert_eq!(smf_stash_merge(None, a1), (a1, None));
        assert_eq!(smf_stash_merge(Some(a1), a5), (a5, None));
        // A smaller value for the same fence never lowers it.
        assert_eq!(smf_stash_merge(Some(a5), a1), (a5, None));
        // A different fence displaces the held one, which is written at once.
        assert_eq!(smf_stash_merge(Some(a5), b2), (b2, Some(a5)));
    }

    #[test]
    fn counter_names_fit_and_are_unique() {
        let mut names: Vec<&str> = COUNTERS.to_vec();
        for n in &names {
            assert!(n.len() <= 14, "{n} is longer than 14");
            assert!(n.chars().all(|c| c.is_ascii_alphanumeric()), "{n}");
        }
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before, "duplicate counter name");
    }

    /// Every listed name is written by `kmd_render`, and `ddi/hws.rs` writes no
    /// `Hws*` name that is not listed.
    #[test]
    fn counter_names_match_kmd_render() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../kmd_render/src/ddi/hws.rs");
        let Ok(text) = std::fs::read_to_string(&src) else {
            assert!(
                std::env::var("HELIOS_REQUIRE_NAME_SCAN").map_or(true, |v| v != "1"),
                "HELIOS_REQUIRE_NAME_SCAN=1 but {} does not exist",
                src.display()
            );
            return;
        };
        for n in COUNTERS {
            assert!(text.contains(&std::format!("b\"{n}\"")), "{n} is not written");
        }
        for piece in text.split("record_named_bytes(b\"").skip(1) {
            let name = piece.split('"').next().unwrap_or("");
            assert!(COUNTERS.contains(&name), "{name} is not in COUNTERS");
        }
    }
}
