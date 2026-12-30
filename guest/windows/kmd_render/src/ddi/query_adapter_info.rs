//! `DxgkDdiQueryAdapterInfo` — report adapter capabilities.
//!
//! Capability reporting for the active render+display adapter. The legacy
//! knob-off render-only shape remains available for recovery/A-B testing.
//!
//! Reference: https://learn.microsoft.com/windows-hardware/drivers/ddi/d3dkmddi/nc-d3dkmddi-dxgkddi_queryadapterinfo

use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::dxgk::_D3DKMDT_COMPUTE_PREEMPTION_GRANULARITY::D3DKMDT_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY;
use crate::dxgk::_D3DKMDT_GRAPHICS_PREEMPTION_GRANULARITY::D3DKMDT_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY;
use crate::dxgk::_DXGK_QUERYADAPTERINFOTYPE::{
    DXGKQAITYPE_64BITONLYCAPS, DXGKQAITYPE_ADAPTERPERFDATA_CAPS, DXGKQAITYPE_DIRTYBITTRACKINGCAPS,
    DXGKQAITYPE_DRIVERCAPS, DXGKQAITYPE_GPUMMUCAPS, DXGKQAITYPE_GPUVERSION,
    DXGKQAITYPE_HARDWARERESERVEDRANGES2, DXGKQAITYPE_HISTORYBUFFERPRECISION,
    DXGKQAITYPE_IOMMU_CAPS, DXGKQAITYPE_PAGETABLELEVELDESC, DXGKQAITYPE_PHYSICAL_MEMORY_CAPS,
    DXGKQAITYPE_QUERYSEGMENT, DXGKQAITYPE_QUERYSEGMENT3, DXGKQAITYPE_QUERYSEGMENT4,
    DXGKQAITYPE_UMDRIVERPRIVATE, DXGKQAITYPE_WDDMDEVICECAPS,
};
use crate::dxgk::*;

use crate::adapter::{AdapterContext, AdapterKnobs};
use crate::ddi::gpummu;
use crate::ddi::wddm_surface::surface;

pub unsafe extern "C" fn dxgkddi_query_adapter_info(
    miniport_device_context: *mut c_void,
    query_adapter_info: *const DXGKARG_QUERYADAPTERINFO,
) -> NTSTATUS {
    if miniport_device_context.is_null() || query_adapter_info.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: valid per the DDI contract; we only read the args struct.
    let args = unsafe { &*query_adapter_info };
    // SAFETY: Dxgkrnl hands back our AdapterContext as the miniport context.
    let adapter = unsafe { &*(miniport_device_context as *const AdapterContext) };

    // DIAG: log every QueryAdapterInfo type dxgkrnl requests during AddAdapter,
    // EXCEPT the steady-state perf-poll types (NODEPERFDATA 0x18 / ADAPTERPERFDATA
    // 0x19) that dxgkrnl polls continuously to feed the Task Manager GPU tab.
    // Those flood the 160-entry diag ring within ~1s and overwrite the one-shot
    // bring-up / failure breadcrumbs we actually need. Gate them out here so the
    // ring stays readable for post-start diagnosis.
    let type_num = args.Type as u32 & 0xFFFF;
    let is_perf_poll = type_num == 0x18 || type_num == 0x19;
    if !is_perf_poll {
        crate::diag::record(0x0100_0000 | type_num);
    }

    match args.Type {
        DXGKQAITYPE_DRIVERCAPS => unsafe { query_driver_caps(adapter, args) },
        DXGKQAITYPE_QUERYSEGMENT => unsafe { query_segments_legacy(adapter, args) },
        DXGKQAITYPE_QUERYSEGMENT3 => unsafe { query_segments3(adapter, args) },
        DXGKQAITYPE_QUERYSEGMENT4 => unsafe { query_segments(adapter, args) },
        DXGKQAITYPE_GPUMMUCAPS => unsafe { gpummu::fill_gpummu_caps(args) },
        DXGKQAITYPE_PAGETABLELEVELDESC => unsafe { gpummu::fill_page_table_level_desc(args) },
        DXGKQAITYPE_WDDMDEVICECAPS => unsafe { query_wddm_device_caps(args) },
        DXGKQAITYPE_PHYSICAL_MEMORY_CAPS => unsafe { query_physical_memory_caps(args) },
        DXGKQAITYPE_IOMMU_CAPS => unsafe { query_zeroed::<DXGK_IOMMU_CAPS>(args) },
        DXGKQAITYPE_HARDWARERESERVEDRANGES2 => unsafe {
            query_zeroed::<DXGK_HARDWARERESERVEDRANGES>(args)
        },
        DXGKQAITYPE_GPUVERSION => unsafe { query_gpu_version(adapter, args) },
        DXGKQAITYPE_UMDRIVERPRIVATE => unsafe { query_umdriver_private(args) },
        DXGKQAITYPE_ADAPTERPERFDATA_CAPS => unsafe {
            query_zeroed::<DXGK_ADAPTER_PERFDATACAPS>(args)
        },
        DXGKQAITYPE_DIRTYBITTRACKINGCAPS => unsafe {
            query_zeroed::<DXGK_DIRTY_BIT_TRACKING_CAPS>(args)
        },
        DXGKQAITYPE_HISTORYBUFFERPRECISION => unsafe { query_history_buffer_precision(args) },
        DXGKQAITYPE_64BITONLYCAPS => unsafe { query_zeroed::<DXGK_64_BIT_ONLY_CAPS>(args) },
        // NVIDIA personality only: NVIDIA's KMD answers the Task Manager perf polls with
        // success, and its UMDs read them. No telemetry exists here, so zeros. The default
        // personality keeps NOT_SUPPORTED (the arm below).
        _DXGK_QUERYADAPTERINFOTYPE::DXGKQAITYPE_NODEPERFDATA
            if crate::ddi::wddm_surface::nvidia_selected() =>
        unsafe { query_zeroed::<DXGK_NODE_PERFDATA>(args) },
        _DXGK_QUERYADAPTERINFOTYPE::DXGKQAITYPE_ADAPTERPERFDATA
            if crate::ddi::wddm_surface::nvidia_selected() =>
        unsafe { query_zeroed::<DXGK_ADAPTER_PERFDATA>(args) },
        // NVIDIA personality only. With hardware scheduling on, AddAdapter fails
        // STATUS_NOT_SUPPORTED (DxgKrnl-Admin 549, StartAdapter_AddAdapterFailed)
        // without it. NVIDIA's KMD answers: all nodes, its paging node, dxgkrnl's
        // DeviceHandle, GpuMmuSupported|MovePagingSupported. The paging node here
        // stays the one DRIVERCAPS reports (0) until paging moves to a copy node.
        _DXGK_QUERYADAPTERINFOTYPE::DXGKQAITYPE_PHYSICALADAPTERCAPS
            if crate::ddi::wddm_surface::nvidia_selected() =>
        unsafe { query_physical_adapter_caps(adapter, args) },
        // NVIDIA personality only (WDDM 3.2 surface): AddAdapter asks for it and
        // fails STATUS_NOT_SUPPORTED without an answer (DxgKrnl-Admin 549). No
        // HDR / virtual-mode / secure-display capability here: all bits clear.
        _DXGK_QUERYADAPTERINFOTYPE::DXGKQAITYPE_DISPLAY_DRIVERCAPS_EXTENSION
            if crate::ddi::wddm_surface::nvidia_selected() =>
        unsafe { query_zeroed::<DXGK_DISPLAY_DRIVERCAPS_EXTENSION>(args) },
        // Everything else stays unsupported until backed by real implementation
        // (checklist rule: "unknown must stay unadvertised"). Notably dxgkrnl
        // steady-state-polls NODEPERFDATA (0x18) and ADAPTERPERFDATA (0x19) to
        // feed the Task Manager GPU tab; virtio-gpu exposes no such telemetry, so
        // NOT_SUPPORTED is the honest answer here — an expected poll, not a gap.
        // PHYSICALADAPTERCAPS (0x0F) stays rejected: answering it (2026-06-22 test)
        // pulls dxgmms2 into per-physical-adapter / per-execution-node setup that
        // dereferences a null node structure our null engine never provides
        // (bugcheck 0x3B SYSTEM_SERVICE_EXCEPTION, AV on null-base+0x210 in
        // dxgmms2+0x9775d). viogpu3d also leaves it unimplemented. So its contract
        // remains undefined for us until we have real execution nodes; D3D11's
        // device-create rejection is NOT this query (DXGI tolerates the rejection).
        other => {
            // DIAG: which type we rejected (suspect if AddAdapter dies right after).
            // Same perf-poll gate as the entry log — 0x18/0x19 flood the ring.
            if !is_perf_poll {
                crate::diag::record(0x0200_0000 | (other as u32 & 0xFFFF));
            }
            STATUS_NOT_SUPPORTED
        }
    }
}

/// A dxgkrnl-supplied **versioned** output buffer: a leading prefix of `T` whose
/// length the running OS chose, which may legitimately be SHORTER than `T`.
///
/// That is the whole reason this type exists. `query_driver_caps`'s size gate
/// deliberately admits `OutputDataSize` values below `size_of::<DXGK_DRIVERCAPS>()`
/// (592 on the bindgen'd 26100 headers) — a caps buffer is versioned, and 540 is
/// all this driver's surface needs. Forming `&mut *(pOutputData as *mut
/// DXGK_DRIVERCAPS)` over such a buffer is undefined behaviour *independent of
/// which fields are touched*: a reference must be dereferenceable for its whole
/// referent type. The old code did exactly that, and then wrote through
/// `args.pOutputData` — a second, separately-derived raw pointer — while that
/// reference was still live and used afterwards, which is additionally a
/// Stacked-Borrows aliasing violation.
///
/// So: **`VersionedOut` never exposes the referent type by reference.** A wrapper
/// that still handed out `&mut T` internally would relocate the defect, not remove
/// it. The only way out of this type is [`VersionedOut::set`], one field at a time,
/// each bounds-checked against the length the OS actually declared.
///
/// The bound also becomes self-maintaining. `REQUIRED_DRIVER_CAPS_SIZE` is a
/// hand-maintained claim — "the last field we write is `SupportDirectFlip`" —
/// that nothing checked against the writes below it. It is true today only by
/// luck: `SupportMultiPlaneOverlay` sits at offset 540, exactly one byte past the
/// checked bound, so `caps.SupportMultiPlaneOverlay = 1` in a future commit would
/// have written past dxgkrnl's allocation in the DDI that gates adapter start.
/// With a per-field check that write is refused and counted instead.
struct VersionedOut {
    base: *mut u8,
    len: usize,
    /// Fields skipped because they did not fit. Reported through `CapTrunc`.
    skipped: u32,
}

impl VersionedOut {
    /// # Safety
    ///
    /// `base` must be valid for writes of `len` bytes and must stay so for the
    /// lifetime of this value. `len` is the size the runtime declared, NOT
    /// `size_of::<T>()`.
    unsafe fn new(base: *mut u8, len: usize) -> Self {
        Self {
            base,
            len,
            skipped: 0,
        }
    }

    /// Write `value` at `offset` if the whole field lies inside the declared
    /// buffer; otherwise count it and skip.
    ///
    /// Skipping rather than returning early is deliberate: a short buffer still
    /// gets the maximal valid prefix of the capability surface, which is what a
    /// versioned buffer means. A caller that needs a field to be mandatory must
    /// enforce that through the minimum-size gate, not through this.
    fn set<F>(&mut self, offset: usize, value: F) {
        let fits = offset
            .checked_add(size_of::<F>())
            .is_some_and(|end| end <= self.len);
        if !fits {
            self.skipped = self.skipped.saturating_add(1);
            return;
        }
        // SAFETY: `base` is valid for writes of `len` bytes (constructor
        // precondition) and the check above proves `offset .. offset +
        // size_of::<F>()` lies inside that range. `write_unaligned` because the
        // buffer's alignment is dxgkrnl's to promise, not ours.
        unsafe { self.base.add(offset).cast::<F>().write_unaligned(value) };
    }
}

/// Byte offset of a `DXGK_DRIVERCAPS` field, including one level of nesting.
///
/// Written as an addition of two `offset_of!`s rather than a nested field path so
/// it composes through the bindgen anonymous-union wrappers as well: for
/// `PresentationCaps`/`FlipCaps`/`SchedulingCaps`/`MemoryManagementCaps` the flags
/// union is the FIRST member of its struct and `Value` is the first member of that
/// union, so the struct's own offset already names the `UINT` view — the same
/// `.Value`-plus-mask convention the bit definitions below use.
macro_rules! caps_offset {
    ($field:ident) => {
        offset_of!(DXGK_DRIVERCAPS, $field)
    };
    ($field:ident, $inner:ty, $sub:ident) => {
        offset_of!(DXGK_DRIVERCAPS, $field) + offset_of!($inner, $sub)
    };
}

/// The caps surface is a pure function of the build's compile-time levers and the
/// service-knob snapshot. It reads the snapshot rather than the registry, so the
/// caps it reports and the segment flags reported alongside them cannot disagree.
unsafe fn query_driver_caps(adapter: &AdapterContext, args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    let knobs = adapter.knobs();
    // The MINIMUM this DDI insists on, unchanged at 540 so the
    // STATUS_BUFFER_TOO_SMALL threshold and the 0x02CF record keep their values.
    // It is no longer load-bearing for memory safety — every write below is
    // individually bounded — but it still states the smallest surface worth
    // reporting.
    const REQUIRED_DRIVER_CAPS_SIZE: usize =
        offset_of!(DXGK_DRIVERCAPS, SupportDirectFlip) + size_of::<BOOLEAN>();

    crate::diag::record(0x01CF_0000 | (args.OutputDataSize & 0xFFFF));
    if (args.OutputDataSize as usize) < REQUIRED_DRIVER_CAPS_SIZE {
        crate::diag::record(0x02CF_0000 | ((REQUIRED_DRIVER_CAPS_SIZE as u32) & 0xFFFF));
        return STATUS_BUFFER_TOO_SMALL;
    }

    // Zero-fill FIRST, through the raw pointer, before any other pointer into the
    // buffer exists. Doing it after deriving a writer is what made the old code
    // an aliasing violation on top of the referent-size one.
    // SAFETY: dxgkrnl gives us `OutputDataSize` writable bytes at `pOutputData`.
    unsafe { core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize) };

    // SAFETY: as above — valid for writes of `OutputDataSize` bytes for the
    // duration of this call, and no other pointer into it is live from here on.
    let mut out =
        unsafe { VersionedOut::new(args.pOutputData as *mut u8, args.OutputDataSize as usize) };

    // 64-bit addressable; no render/memory features are advertised here yet.
    // `HighestAcceptableAddress` is a LARGE_INTEGER union whose `QuadPart` is the
    // full 8-byte view at offset 0.
    out.set::<i64>(caps_offset!(HighestAcceptableAddress), -1);
    let max_allocation_list_slot_id: UINT = 0xFFFF;
    out.set(
        caps_offset!(MaxAllocationListSlotId),
        max_allocation_list_slot_id,
    );
    let aperture_segment_commit_limit: SIZE_T = aperture_commit_limit() as SIZE_T;
    out.set(
        caps_offset!(ApertureSegmentCommitLimit),
        aperture_segment_commit_limit,
    );
    // The hardware cursor (`HwCursor`, `ddi::hw_cursor`): a 256x256 monochrome / color /
    // masked-color pointer when the knob and the host allow it, else none (zeros: dxgkrnl
    // draws a software cursor, which independent flip loses).
    if crate::ddi::hw_cursor::advertised(adapter) {
        let max_pointer: UINT = crate::ddi::hw_cursor::pointer_max();
        out.set(caps_offset!(MaxPointerWidth), max_pointer);
        out.set(caps_offset!(MaxPointerHeight), max_pointer);
        let pointer_caps: UINT = crate::ddi::hw_cursor::pointer_caps();
        out.set(caps_offset!(PointerCaps), pointer_caps);
    }
    // `SmoothRotCaps` (default 0): report `SupportSmoothRotation`, as the virtio-gpu and QXL
    // display-only drivers do (an A/B lever for the hardware cursor, which dxgkrnl never uses on
    // this adapter as of 400.2). The KMD accepts identity rotation only either way.
    if crate::ddi::hw_cursor::smooth_rotation() {
        let smooth: BOOLEAN = 1;
        out.set(caps_offset!(SupportSmoothRotation), smooth);
    }
    // Not a legacy VGA device.
    let support_non_vga: BOOLEAN = 1;
    out.set(caps_offset!(SupportNonVGA), support_non_vga);

    // One value drives this, DXGKQAITYPE_WDDMDEVICECAPS and DriverEntry's
    // DRIVER_INITIALIZATION_DATA.Version. Dxgkrnl rejects internally
    // inconsistent version/capability surfaces during AddAdapter.
    let wddm_version = surface().driver_caps_version();
    out.set(caps_offset!(WDDMVersion), wddm_version);
    out.set(
        caps_offset!(
            PreemptionCaps,
            D3DKMDT_PREEMPTION_CAPS,
            GraphicsPreemptionGranularity
        ),
        D3DKMDT_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY,
    );
    out.set(
        caps_offset!(
            PreemptionCaps,
            D3DKMDT_PREEMPTION_CAPS,
            ComputePreemptionGranularity
        ),
        D3DKMDT_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY,
    );
    let support_per_engine_tdr: BOOLEAN = 1;
    out.set(caps_offset!(SupportPerEngineTDR), support_per_engine_tdr);

    // Required WDDM 1.2+ render-only caps. Bit positions verified field-by-field
    // against WDK 10.0.26100 `shared/d3dkmddi.h` (2026-06-18). `__bindgen_anon_1`
    // is the cap union; `.Value` is its UINT view of the bitfield struct, so a
    // named mask written to `.Value` is the stable, layout-independent way to set
    // a single documented bit.
    //
    //   DXGK_PRESENTATIONCAPS:      bit 2 = SupportKernelModeCommandBuffer
    //   DXGK_FLIPCAPS:              bit 1 = FlipOnVSyncMmIo
    //   DXGK_SCHEDULINGCAPS:        bit 0 = MultiEngineAware, bit 2 = PreemptionAware
    //   DXGK_MEMORYMANAGEMENTCAPS:  bit 3 = SectionBackedPrimary
    //
    // COHERENCE DEBT (tracked in WDDM_RENDER_ONLY_DDI_CHECKLIST.md): these are
    // MANDATORY for a WDDM 3.2 render-only adapter to load, but the paths behind
    // them are still the null bring-up engine — SupportKernelModeCommandBuffer
    // implies a working DxgkDdiRenderKm, FlipOnVSyncMmIo a real flip path,
    // PreemptionAware a preemptible scheduler. Gate 2/3 must make these real
    // (or stop advertising them); do not treat their presence as proof of support.
    // STEP-0 CAP BISECT RESULT (GATE2_3_CAPS_BACKING.md, 2026-06-18): dropping
    // FlipOnVSyncMmIo regresses to Code 43 even with SectionBackedPrimary present
    // (`.59` dropped Flip+SectionBackedPrimary → 43; `.60` re-added
    // SectionBackedPrimary, kept Flip dropped → still 43). So `FlipOnVSyncMmIo` is
    // MANDATORY for dxgkrnl render-adapter load even on a render-only adapter —
    // these caps are NOT over-advertised and cannot be honestly dropped; they
    // must be BACKED with real impl (Gate 2/3). Full mandatory set restored below.
    // GDI HW ACCELERATION IS NOT ADVERTISED, and there is no configuration in
    // which it can be. `DXGK_PRESENTATIONCAPS::SupportKernelModeCommandBuffer`
    // (bit 2) is the opt-in that makes dxgkrnl route all GDI-drawn window content
    // through `DxgkDdiRenderGdi`; Helios does not implement a GDI raster engine, so
    // the honest answer is 0 and win32k rasterizes GDI on the CPU into CpuVisible
    // allocations instead (Windows' canonical redirection path).
    //
    // History, because the bit was once believed load-mandatory: bisected
    // 2026-07-02 (v22.22.34.0) as dropping it => CM_PROB_FAILED_ADD; that result
    // was overturned by the 2026-07-06 `GdiAccelMode=0` A/B, which bound Code 0 and
    // rendered the desktop correctly with zero RenderGdi traffic. GDI HW
    // acceleration is documented as OPTIONAL (gdi-hardware-acceleration.md) and
    // viogpu3d — the closest WDDM driver to Helios — never sets it. The mode-0
    // default shipped from then on, and the KMD CPU blitter it kept alive was
    // deleted in 22.22.180.0 together with the `GdiAccelMode` rollback knob
    // (reachability re-proven the same boot: with every `Gd*` service value
    // deleted, a full GDI-heavy session — explorer restart, maximized notepad, GDI
    // canary, repaint, paintcap — reproduced none of them).
    const SCHEDULINGCAPS_MULTI_ENGINE_AWARE: u32 = 1 << 0;
    const SCHEDULINGCAPS_PREEMPTION_AWARE: u32 = 1 << 2;
    const MEMORYMANAGEMENTCAPS_SECTION_BACKED_PRIMARY: u32 = 1 << 3;
    // Do not set WDDM 2.0+ GPU virtual-addressing/GpuMmu bits while the driver
    // advertises a WDDM 1.3 interface. The GpuMmu work remains in-tree, but the
    // public capability surface must stay self-consistent or dxgkrnl can reject
    // the adapter before StartDevice.
    // Cross-adapter resource support (DXGK_VIDMMCAPS bit 4, WDDM_FAKE_VIDMM_RESEARCH
    // §A1). PATH-A LEVER (2026-06-22): the Looking Glass IDD selects Helios as its
    // render adapter, but the OS builds 0 display paths and never assigns the
    // indirect monitor a swapchain. WARP — itself a render-ONLY adapter with no
    // VidPN sources — works in that slot, so the gap is NOT a missing VidPN source;
    // it is that the IddCx composition swapchain surface is a CROSS-ADAPTER resource
    // (created as a standard allocation, opened on the render GPU via
    // GetStandardAllocationDriverData — see
    // display/rendering-on-a-discrete-gpu-using-cross-adapter-resources.md). An
    // adapter that does not declare CrossAdapterResource cannot be used as the
    // cross-adapter render side, so the OS cannot stand up the swapchain → no path.
    // Declaring it (the user-mode SupportCrossAdapterResource bit derives from this)
    // lets the OS attempt the cross-adapter composition surface on Helios. Gated so
    // it is reversible if it destabilizes boot (flip false + redeploy / gpu-gl-out).
    const MEMORYMANAGEMENTCAPS_CROSS_ADAPTER_RESOURCE: u32 = 1 << 4;
    // DXGK_VIDMMCAPS bit positions (verified against the generated bitfield order
    // in dxgk_bindings: bit5 = VirtualAddressingSupported, bit6 = GpuMmuSupported).
    // The GpuMmu opt-in is the WDDM 2.0+ GPU-virtual-addressing memory model that
    // gates monitored fences; declared together with the WDDM 3.2 version above and
    // GetNodeMetadata.GpuMmuSupported below so the cap surface is self-consistent.
    const MEMORYMANAGEMENTCAPS_VIRTUAL_ADDRESSING_SUPPORTED: u32 = 1 << 5;
    const MEMORYMANAGEMENTCAPS_GPU_MMU_SUPPORTED: u32 = 1 << 6;

    let mut mem_caps = MEMORYMANAGEMENTCAPS_SECTION_BACKED_PRIMARY;
    if knobs.cross_adapter {
        mem_caps |= MEMORYMANAGEMENTCAPS_CROSS_ADAPTER_RESOURCE;
    }
    if surface().gpu_mmu() {
        mem_caps |= MEMORYMANAGEMENTCAPS_VIRTUAL_ADDRESSING_SUPPORTED
            | MEMORYMANAGEMENTCAPS_GPU_MMU_SUPPORTED;
    }
    // `VidMmCapsX` (default 0: `mem_caps` unchanged): the GPU-memory redirection experiment
    // (`docs/vram-redirection.md` 5.2) may add `NonCpuVisiblePrimary` and nothing else.
    let mem_caps = knobs.vidmm_caps(mem_caps).reported;
    crate::diag::record_named_bytes(b"VmCapsRep", mem_caps);

    // No GDI hardware acceleration (see the note above): every documented
    // DXGK_PRESENTATIONCAPS bit stays clear — unless `GdiAccel` = 1, the copy-engine
    // GDI acceleration experiment (`ddi/gdi_accel.rs`, docs/vram-redirection.md 10),
    // which reports `helios_kmd_logic::gdi_accel::ACCEL_CAPS`. Absent knob: 0, as before.
    // `NvGdi` = 1 (NVIDIA personality, `ddi/nv_gdi.rs`) reports the same word.
    let presentation_caps: UINT = crate::ddi::gdi_accel::reported_caps(&knobs);
    // BOTH MMIO flip capabilities, and the second one is a FIX, measured
    // 2026-07-29 (KMD 22.22.197.0).
    //
    // `FlipOnVSyncMmIo` alone covers only flips with a nonzero flip interval.
    // dxgkrnl's fallback for an interval-0 (IMMEDIATE) flip is the DMA-BUFFER
    // flip contract: it calls `DxgkDdiPresent` with a non-NULL `pDmaBuffer` and
    // then never calls `DxgkDdiSetVidPnSourceAddress` at all, because in that
    // contract the driver is supposed to program the display itself when the
    // flip DMA buffer executes. Helios does not implement that arm — its flip
    // arm deliberately declines to program scanout, which is correct ONLY for
    // the MMIO contract — so every immediate flip was accepted, counted, and
    // dropped on the floor.
    //
    // The measurement, from the unsampled `ddi/scanout_trace` census over one
    // Fire Strike Combined run (`tmp/perf/trace-comb-fi0.txt` vs `-fi8.txt`):
    // DWM presents at `(FlipInterval=1, pDmaBuffer=NULL)` and a fullscreen app
    // at `(FlipInterval=0, pDmaBuffer!=NULL)`, with IDENTICAL
    // `DXGKARG_PRESENT.Flags` (`Flip|FlipWithNoWait`) in both cases — so the
    // flags are not the discriminator and the flip interval is. With
    // `FlipOnVSyncMmIo` only: 839 flips during the run, 0 of them MMIO, 0
    // `SET_SCANOUT_BLOB`, and `SetVidPnSourceAddress` named ONE resource twice
    // and then went silent for 36 s while the app rotated two backbuffers.
    // Adding `FlipImmediateMmIo`: 1151 flips, ALL MMIO, 948 `SET_SCANOUT_BLOB`,
    // and both backbuffers bound and flushed. That is the pinned-scanout defect.
    //
    // It is an honest advertisement, not a second unbacked cap: a Helios "flip"
    // IS a `SET_SCANOUT_BLOB`, which has no vertical-blank to wait for.
    //
    // `FlipCapsX` (service key, default 0) is a mask of EXTRA raw `DXGK_FLIPCAPS` bits OR'd into
    // the word (`helios_kmd_logic::flip_flags`): only 4 `FlipIndependent`, 5 `DdiPresentForIFlip`
    // and 6 `FlipImmediateOnHSync` are accepted, for the independent-flip probe S-0a
    // (docs/zero-copy-present.md). It is read once per StartDevice with the rest of
    // `AdapterKnobs`. 0 reports exactly `FlipOnVSyncMmIo`, as before.
    // `FlipImmediateMmIo` (bit 3) is reported with `ImmFlip` bit 2 (default on,
    // `helios_kmd_logic::immediate_flip::flip_caps`). Without it dxgkrnl turns a promoted
    // application's tearing presents into `FlipOnNextVSync` flips (measured on 405.49), and before
    // independent flip it sent interval-0 flips down the DMA-buffer contract
    // (`PresentFlipPrivate`), which stays implemented. The MMIO contract treats an immediate flip as
    // complete when `SetVidPnSourceAddress` returns at DIRQL; the worker programs it a moment later,
    // so the application may reuse the previous buffer while the host still shows it. For a flip
    // that asked not to wait for a retrace that is the expected tear (on 2026-07-29, with the copy
    // path and every flip immediate, it showed as frames written while on screen, defect 0ab).
    // `ImmFlip` without bit 2 (3) restores the old caps.
    let flip_caps: UINT = knobs.flip_caps().reported;
    // `HwQueuePktCap`: DXGK_VIDSCHCAPS::HwQueuePacketCap, bits 7..10 (after
    // No64BitAtomics bit 5 and LowIrqlPreemptCommand bit 6; WDK 10.0.26100
    // d3dkmddi.h), the most DMA packets dxgkrnl queues to a node. 0 leaves the
    // OS default. A WDDM 2.3+ field: with this driver's 2.1 DDI dxgkrnl may
    // ignore it. No64BitAtomics stays 0: the GPU's semaphore releases are 64-bit.
    let scheduling_caps: UINT = SCHEDULINGCAPS_MULTI_ENGINE_AWARE
        | SCHEDULINGCAPS_PREEMPTION_AWARE
        | ((knobs.hw_queue_packet_cap & 0xF) << 7);
    crate::diag::record_named_bytes(b"HwQPktCapV", knobs.hw_queue_packet_cap & 0xF);
    out.set(caps_offset!(PresentationCaps), presentation_caps);
    out.set(caps_offset!(FlipCaps), flip_caps);
    // What was actually advertised, so a knob that silently read as its default
    // cannot be mistaken for a knob that had no effect (`ScanoutForceReject`
    // read as 0 on every boot for exactly that reason and cost a deploy cycle).
    crate::diag::record_named_bytes(b"FlipCapV", flip_caps);
    out.set(caps_offset!(SchedulingCaps), scheduling_caps);
    out.set(caps_offset!(MemoryManagementCaps), mem_caps);
    // PagingNode = 0 (single engine node). MemoryManagementCaps.PagingNode is the
    // second field of DXGK_VIDMMCAPS, after the flags union; the zero-fill at the
    // top of this fn already leaves it 0, which is what we want.

    // `MaxQueuedFlipOnVSync` is "the number of flips that can be queued and
    // pending at the graphics hardware" (WDK). The historical advertisement was
    // the hard literal 1, which is the most restrictive contract WDDM has: it
    // means dxgkrnl may not issue present N+1's flip until flip N has retired.
    //
    // For Helios that is a REAL serialisation, not a formality, because a flip's
    // DMA fence is honest — `dxgkddi_submit_command_virtual` queues it behind the
    // venus work outstanding at submit and completes it from the interrupt DPC —
    // so "flip N retired" means "frame N finished on the host GPU". At depth 1
    // the guest producer and the host GPU therefore cannot overlap at all, which
    // is what the 2026-08-04 GT1 measurement found: 16% of presents blocked 1-19
    // ms inside dxgkrnl while `DxgkDdiPresent` itself averaged 7.9 us, and GT1
    // and GT2 had converged on one number.
    //
    // Nothing in this driver holds a per-flip resource that a deeper queue could
    // exhaust: `arm_dma_flip_programming` publishes into ONE coalescing pending
    // slot (`VpCoal`/`DEFERRED_REPLACED`) whose newest entry wins, and it already
    // coalesces the large majority of flips at depth 1.
    //
    // `FlipDoneHost` (`ddi::host_flip_done`) raises the default to 2: with flips retiring when the
    // host really showed them (up to a period later than the timer would), a depth of 1 would
    // stall the application behind every host present. An explicit `FlipQueueN` still wins.
    const FLIP_QUEUE_DEPTH_DEFAULT: u32 = 1;
    const FLIP_QUEUE_DEPTH_FLIP_DONE_HOST: u32 = 2;
    /// Bound on the advertised depth. Not a WDK limit — a guard so a mistyped
    /// service value cannot ask dxgkrnl to queue an absurd number of flips.
    const FLIP_QUEUE_DEPTH_MAX: u32 = 16;
    let max_queued_flip_on_vsync: UINT = crate::diag::read_config_dword(
        crate::diag::knobs::FLIP_QUEUE_DEPTH,
        if helios_kmd_logic::host_flip_done::Mode::from_knob(knobs.flip_done).is_on() {
            FLIP_QUEUE_DEPTH_FLIP_DONE_HOST
        } else {
            FLIP_QUEUE_DEPTH_DEFAULT
        },
    )
    .clamp(1, FLIP_QUEUE_DEPTH_MAX);
    out.set(caps_offset!(MaxQueuedFlipOnVSync), max_queued_flip_on_vsync);
    // The NVIDIA personality flips through MPO3 (`ddi::mpo3`): one plane, immediate
    // flips allowed, the same queue depth.
    {
        use crate::ddi::mpo3::{part, PART_CAPS, PART_IMMEDIATE, PART_QUEUE};
        if part(PART_CAPS) {
            // dxgkrnl's adapter start refuses SupportMultiPlaneOverlay without at
            // least one overlay plane ("doesn't report any overlay planes or panel
            // fitter", 1..=8) and without SupportDirectFlip (set below).
            out.set(caps_offset!(SupportMultiPlaneOverlay), 1 as BOOLEAN);
            out.set(caps_offset!(MaxOverlayPlanes), 1 as UINT);
        }
        if part(PART_IMMEDIATE) {
            out.set(caps_offset!(SupportMultiPlaneOverlayImmediateFlip), 1 as BOOLEAN);
        }
        if part(PART_QUEUE) {
            out.set(caps_offset!(MaxQueuedMultiPlaneOverlayFlipVSync), max_queued_flip_on_vsync);
        }
        // `MaxHwQueuedFlips` (`ddi::hwfq`): only when dxgkrnl enabled DXGK_FEATURE_HWFLIPQUEUE.
        let hw_queued = crate::ddi::hwfq::max_hw_queued_flips();
        if hw_queued > 1 {
            out.set(caps_offset!(MaxHwQueuedFlips), hw_queued as UINT);
        }
        crate::diag::record_named_bytes(b"HfqCap", hw_queued);
    }
    // Same reason as `FlipCapV`: what was ADVERTISED, so a knob that read as its
    // default cannot be mistaken for a knob that had no effect.
    crate::diag::record_named_bytes(b"FlipQueV", max_queued_flip_on_vsync);
    // `SupportDirectFlip`: whether DWM may flip an application's swap-chain buffer to the
    // screen instead of composing it (Direct Flip, and with `FlipIndependent |
    // DdiPresentForIFlip` in the flip caps, independent flip: docs/independent-flip.md).
    // The adapter has a display half: a promoted application's buffer is scanned out by the
    // same flip arms DWM's chain takes (`ForeignFlip` for an NVK buffer, the Venus direct
    // bind for a `pPrimaryDesc` one), and the KMD completes every flip it is given, shown or
    // kept. It stays 0 by default only because promotion is opt-in while it is measured:
    // `IndepFlip` (the whole set: this cap, the aperture segment's `DirectFlip` flag and the
    // two flip-caps bits) or `DirectFlipCaps` (this cap and the segment flag alone, the
    // older A/B lever) set it; `knobs.direct_flip` carries the result (AdapterKnobs::read),
    // so the caps and the segment descriptors cannot disagree. The UMD's
    // `CheckDirectFlipSupport` (knob `DirectFlipSupport`) is the third door. The value
    // lands in the 0x01D7 diag record bit 2. (The old denial here dated from when the
    // display was an IddCx capture and the KMD scanned out nothing; that premise is gone.)
    // MPO (`ddi::mpo3` caps) requires it: dxgkrnl fails the adapter start otherwise.
    let support_direct_flip: BOOLEAN = if knobs.direct_flip
        || crate::ddi::mpo3::part(crate::ddi::mpo3::PART_CAPS)
    {
        1
    } else {
        0
    };
    out.set(caps_offset!(SupportDirectFlip), support_direct_flip);
    // `D3d12Node`: a second 3D node (ordinal 1) for the D3D12 UMD's contexts,
    // completed independently of node 0 (`virtio::gpu`, "WDDM nodes"). The count
    // dxgkrnl gets here is the one every per-node path validates against.
    // The NVIDIA personality reports NVIDIA's 16 nodes (`kmd_logic::hws::NVIDIA_NODES`),
    // which its UMDs enumerate; the default personality is unchanged.
    let nb_asymetric_processing_nodes: UINT = if crate::ddi::wddm_surface::nvidia_selected() {
        helios_kmd_logic::hws::NVIDIA_NODES.len() as UINT
    } else if knobs.d3d12_node {
        2
    } else {
        1
    };
    crate::virtio::gpu::WDDM_NODE_COUNT.store(nb_asymetric_processing_nodes, Ordering::Relaxed);
    out.set(
        caps_offset!(
            GpuEngineTopology,
            DXGK_GPUENGINETOPOLOGY,
            NbAsymetricProcessingNodes
        ),
        nb_asymetric_processing_nodes,
    );

    // Recorded from the LOCALS, not read back out of dxgkrnl's buffer. Reading
    // back would need a second pointer into it for no benefit, and a field that
    // `set` skipped would report as 0 rather than as the value this driver
    // believes it advertised — `CapTrunc` is what says a field was dropped.
    crate::diag::record(0x01D0_0000 | ((wddm_version as u32) & 0xFFFF));
    crate::diag::record(0x01D1_0000 | (presentation_caps & 0xFFFF));
    crate::diag::record(0x01D2_0000 | (flip_caps & 0xFFFF));
    crate::diag::record(0x01D3_0000 | (scheduling_caps & 0xFFFF));
    crate::diag::record(0x01D4_0000 | (mem_caps & 0xFFFF));
    crate::diag::record(0x01D5_0000 | (max_allocation_list_slot_id & 0xFFFF));
    // ENCODING CHANGE, declared: this record now carries the limit in MiB.
    // `ApertureSegmentCommitLimit` was truncated to its low 16 bits, and 64 MiB
    // has none — so 0x01D6 read 0x01D6_0000 on every boot regardless of the
    // value, which made it useless for exactly the thing it exists to report.
    crate::diag::record(0x01D6_0000 | ((aperture_commit_limit() >> 20) as u32 & 0xFFFF));
    crate::diag::record(
        0x01D7_0000
            | (((support_non_vga as u32) & 1) << 0)
            | (((support_per_engine_tdr as u32) & 1) << 1)
            | (((support_direct_flip as u32) & 1) << 2),
    );
    crate::diag::record(0x01D8_0000 | (nb_asymetric_processing_nodes & 0xFFFF));

    // Ungated: a truncated capability surface must be visible on a default boot.
    // Written unconditionally (not only when nonzero) so the value describes THIS
    // query rather than the last one that happened to truncate.
    crate::diag::fault(crate::diag::FaultCounter::CapTrunc, out.skipped);

    STATUS_SUCCESS
}

unsafe fn query_zeroed<T>(args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<T>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    // SAFETY: pOutputData points to a writable object of the requested type.
    unsafe { core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize) };
    STATUS_SUCCESS
}

unsafe fn query_physical_adapter_caps(
    adapter: &AdapterContext,
    args: &DXGKARG_QUERYADAPTERINFO,
) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_PHYSICALADAPTERCAPS>() {
        return STATUS_BUFFER_TOO_SMALL;
    }
    let Ok(dxg) = adapter.dxgkrnl() else {
        return STATUS_DEVICE_NOT_READY;
    };
    // SAFETY: pOutputData points to a writable DXGK_PHYSICALADAPTERCAPS.
    unsafe { core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize) };
    let caps = unsafe { &mut *(args.pOutputData as *mut DXGK_PHYSICALADAPTERCAPS) };
    caps.NumExecutionNodes = helios_kmd_logic::hws::NVIDIA_NODES.len() as u16;
    caps.PagingNodeIndex = 0;
    caps.DxgkPhysicalAdapterHandle = dxg.DeviceHandle;
    // SAFETY: plain bitfield setters on the flags union's struct arm.
    unsafe { caps.Flags.__bindgen_anon_1.__bindgen_anon_1.set_GpuMmuSupported(1) };
    crate::diag::record_named_bytes(b"NvPhysCaps", u32::from(caps.NumExecutionNodes));
    STATUS_SUCCESS
}

unsafe fn query_wddm_device_caps(args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_WDDMDEVICECAPS>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    // SAFETY: pOutputData points to a DXGK_WDDMDEVICECAPS of sufficient size.
    let caps = unsafe { &mut *(args.pOutputData as *mut DXGK_WDDMDEVICECAPS) };
    unsafe { core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize) };
    caps.WDDMVersion = surface().driver_caps_version();
    STATUS_SUCCESS
}

unsafe fn query_physical_memory_caps(args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_PHYSICAL_MEMORY_CAPS>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    // SAFETY: pOutputData points to a DXGK_PHYSICAL_MEMORY_CAPS of sufficient size.
    let caps = unsafe { &mut *(args.pOutputData as *mut DXGK_PHYSICAL_MEMORY_CAPS) };
    unsafe { core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize) };
    caps.HighestVisibleAddress.QuadPart = -1;
    STATUS_SUCCESS
}

fn nvidia_umd_enabled() -> bool {
    crate::virtio::nvda::enabled()
}

/// Captured NVIDIA 610.88 ABI, pinned to the Blackwell personality and the RTX
/// 5090 IDs in this template.
const NVIDIA_UMD_PRIVATE: &[u8; 50_600] = include_bytes!("nvidia_umd_private.bin");

/// Where the template carries the adapter LUID (LowPart, then HighPart): the
/// capture machine's 0x7a45. nvwgf2umx opens the adapter by this LUID
/// (D3DKMTOpenAdapterFromLuid), so it must be this adapter's.
const UMD_PRIVATE_LUID_AT: usize = 0xc45c;

/// Where the template carries the calling process id (u32): NVIDIA's KMD writes the
/// caller's there on every query; the template holds its capture process's 12300.
const UMD_PRIVATE_PID_AT: usize = 0x741f;

/// This adapter's LUID from `DxgkDdiStartDevice` (LowPart | HighPart << 32).
static ADAPTER_LUID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Record the LUID dxgkrnl assigned at StartDevice.
pub(crate) fn note_adapter_luid(low: u32, high: i32) {
    ADAPTER_LUID.store(
        u64::from(low) | (u64::from(high as u32) << 32),
        core::sync::atomic::Ordering::Relaxed,
    );
}

unsafe fn query_umdriver_private(args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if !nvidia_umd_enabled() {
        return STATUS_NOT_SUPPORTED;
    }
    if (args.OutputDataSize as usize) < NVIDIA_UMD_PRIVATE.len() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    // SAFETY: the size gate proves the output can hold exactly this template;
    // bytes beyond it remain untouched when dxgkrnl supplies a larger buffer.
    unsafe {
        core::ptr::copy_nonoverlapping(
            NVIDIA_UMD_PRIVATE.as_ptr(),
            args.pOutputData as *mut u8,
            NVIDIA_UMD_PRIVATE.len(),
        );
    }
    // SAFETY: inside the template-sized prefix checked above; `PsGetCurrentProcessId` has
    // no preconditions at PASSIVE_LEVEL, where this query runs in the caller's context.
    unsafe {
        core::ptr::write_unaligned(
            (args.pOutputData as *mut u8).add(UMD_PRIVATE_PID_AT) as *mut u32,
            wdk_sys::ntddk::PsGetCurrentProcessId() as usize as u32,
        );
    }
    let luid = ADAPTER_LUID.load(core::sync::atomic::Ordering::Relaxed);
    if luid != 0 {
        // SAFETY: inside the template-sized prefix checked above.
        unsafe {
            core::ptr::write_unaligned(
                (args.pOutputData as *mut u8).add(UMD_PRIVATE_LUID_AT) as *mut u64,
                luid,
            );
        }
    }
    STATUS_SUCCESS
}

unsafe fn query_gpu_version(
    _adapter: &AdapterContext,
    args: &DXGKARG_QUERYADAPTERINFO,
) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_GPUVERSION>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    let gpu_architecture: &[u8] = if nvidia_umd_enabled() {
        b"Blackwell"
    } else {
        b"virtio-gpu"
    };

    // SAFETY: pOutputData points to a DXGK_GPUVERSION of sufficient size.
    let version = args.pOutputData as *mut DXGK_GPUVERSION;
    unsafe {
        core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize);
        write_wchar_z_unaligned(
            core::ptr::addr_of_mut!((*version).BiosVersion) as *mut WCHAR,
            32,
            b"helios-virtio-gpu",
        );
        write_wchar_z_unaligned(
            core::ptr::addr_of_mut!((*version).GpuArchitecture) as *mut WCHAR,
            32,
            gpu_architecture,
        );
    }
    STATUS_SUCCESS
}

unsafe fn query_history_buffer_precision(args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGKARG_HISTORYBUFFERPRECISION>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    // SAFETY: pOutputData points to a DXGKARG_HISTORYBUFFERPRECISION of sufficient size.
    let precision = unsafe { &mut *(args.pOutputData as *mut DXGKARG_HISTORYBUFFERPRECISION) };
    unsafe {
        core::ptr::write_bytes(args.pOutputData as *mut u8, 0, args.OutputDataSize as usize);
    }
    // Dxgkrnl validates history-buffer timestamp precision during
    // ADAPTER_RENDER bring-up and accepts 32..64 bits.
    precision.PrecisionBits = 32;
    STATUS_SUCCESS
}

unsafe fn write_wchar_z_unaligned(dst: *mut WCHAR, dst_len: usize, ascii: &[u8]) {
    let len = core::cmp::min(dst_len.saturating_sub(1), ascii.len());
    for i in 0..len {
        unsafe { core::ptr::write_unaligned(dst.add(i), ascii[i] as WCHAR) };
    }
    if dst_len != 0 {
        unsafe { core::ptr::write_unaligned(dst.add(len), 0) };
    }
}

/// GPU-VA base of the aperture segment's address window (matches viogpu3d's
/// `0xC0000000`). An aperture is address-space only; the value just needs to be a
/// plausible, non-overlapping window base.
const APERTURE_BASE_ADDRESS: i64 = 0xC000_0000;
/// Global cap on aperture-segment commitment, reported as
/// `DXGK_DRIVERCAPS.ApertureSegmentCommitLimit`.
///
/// One constant for one resource. It was a bare literal in `query_driver_caps`
/// with no explanatory comment — unlike every other cap in that function — while
/// [`APERTURE_SEGMENT_SIZE`] independently described the same aperture, so two
/// numbers described one thing in one file.
///
/// ⚠ Per `calculating-graphics-memory.md`, this field is a GLOBAL cap that
/// REDUCES the OS-computed `SharedSystemMemory`, and the documentation advises
/// against reducing it; viogpu3d never sets it at all. Changing the VALUE is
/// therefore a separate, evidence-gated commit — it is an advertised capability,
/// and the stage rule requires the measurement first. This commit only stops it
/// being a magic number.
const APERTURE_COMMIT_LIMIT: u64 = 64 * 1024 * 1024;

/// Aperture window length. viogpu3d uses 1 GiB (`256 * 1024 * 4096`).
const APERTURE_SEGMENT_SIZE: SIZE_T = 256 * 1024 * 4096;

/// The commit limit in force: `NvApCommitMb` (MiB) in the NVIDIA personality, default 8 GiB.
///
/// `ApertureSegmentCommitLimit` caps the system memory VidMm lets GPU allocations commit
/// (it reduces the OS-computed `SharedSystemMemory`). 64 MiB made VidMm block
/// `CreateAllocation` under trim/eviction pressure while NVIDIA's UMD loads (Steel Nomad
/// D3D12: the render thread sat in `DxgkCreateAllocation` while the GPU waited on a value that
/// thread writes next — a deadlock that ended in CTX SWITCH TIMEOUT). The Helios personality
/// keeps 64 MiB. `NvApCommitMb=64` restores the old value.
fn aperture_commit_limit() -> u64 {
    if !crate::ddi::wddm_surface::nvidia_selected() {
        return APERTURE_COMMIT_LIMIT;
    }
    let mb = crate::diag::read_config_dword(crate::diag::KnobName::new(b"NvApCommitMb"), 8192);
    let mb = u64::from(mb.clamp(64, 65536));
    crate::diag::record_named_bytes(b"NvApCommitMbEff", mb as u32);
    mb << 20
}

// WHY THE APERTURE IS ALWAYS SEGMENT 0 — from the live-KD decode of dxgmms2's
// paging DMA-pool init (INITDMAPOOLS_HANDOVER.md, 2026-06-21).
//
// `VIDMM_GLOBAL::InitDmaPools` builds ONE paging DMA pool and validates the FIRST
// reported segment (`segdesc[0]`): it requires that segment's per-attribute
// object's "can host a paging buffer" flag (`[attr+0x68] & 1`). A CPU-visible
// *memory* segment (the BAR) NEVER has that flag; a linear **aperture** segment
// does (classic WDDM paging-buffer backing via MAP_APERTURE_SEGMENT — what the
// proven viogpu3d driver reports, WDDM_FAKE_VIDMM §A2.2). The decode also showed
// VidMm DROPS a system-RAM-backed memory segment (only the BAR registered), so
// the old "RAM paging segment id 2" never existed.
//
// The `REPORT_APERTURE_PAGING_SEGMENT` lever that used to sit here selected
// between this and a BAR-only shape whose own doc comment described it as
// rejected by InitDmaPools with Code 43 *by design*. It was a `const bool = true`,
// so the false branch was const-folded out of the binary while still widening the
// state space every reader of `query_segments` had to consider. Deleted with the
// rest of the known-rejected shapes; the aperture-first rule is now unconditional
// and stated once, here.

/// WDDM-sync-redesign M1 (2026-06-25) raised the adapter off the bring-up WDDM 1.3
/// surface so the OS enables the monitored-fence path that `D3DDDI_MONITORED_FENCE`
/// requires. That lever, and the display-surface lever that used to sit beside it,
/// are now the single [`crate::ddi::wddm_surface::SURFACE`] value — a partial raise
/// is internally inconsistent, dxgkrnl rejects it at AddAdapter, and two
/// independently-readable bools could express exactly that. See
/// `ddi/wddm_surface.rs` for the level history and `WDDM_SYNC_REDESIGN.md` M1.
///
/// The GpuMmu DDI surface (GPUMMUCAPS, page-table-level desc, SetRootPageTable,
/// GetRootPageTableSize, BuildPagingBuffer, SubmitCommand/SubmitCommandVirtual,
/// CreateProcess) is implemented (decorative/null engine), so the level only flips
/// the capability *declaration*.
// `DirectFlipCaps` and `CrossAdaptCaps` used to be read here, by a helper each,
// on every call. `DirectFlipCaps` alone cost FOUR registry reads per AddAdapter
// (the caps path plus once inside each of the three aperture descriptor writers)
// and could therefore change value mid-AddAdapter. Both now arrive through
// `AdapterKnobs`, snapshotted once at StartDevice — see that type for the
// inconsistency this closes.
//
// `CrossAdaptCaps` is the gate for the cross-adapter *redirected-bitblt*
// windowed present: without `DXGK_VIDMMCAPS.CrossAdapterResource` the OS never
// attempts it, so every legacy BLT-model swapchain (DXUT/FaceWorks, older
// 3DMark) is declared `DXGI_STATUS_OCCLUDED` and renders transparent
// (root-caused 2026-07-08 with `tools/d3d11_triangle.cpp`: FLIP composites, BLT
// occludes). The redirection-surface machinery already exists — GDISURFACE is
// handled in `GetStandardAllocationDriverData` and backed by a real venus blob
// in `create_one`; this cap is the only gate. Its value is visible in the
// `0x01D4` MemoryManagementCaps diag record (CrossAdapterResource = bit 4).

/// `PagingBufferSize` reported by the WDDM 2.x `QUERYSEGMENT4` surface.
///
/// R1015. This was a bare `64 * 1024`, and the two older surfaces reported a
/// bare `10 * 4096` -- one contract with three call sites and two different
/// answers, which read as an accident and is not one.
const PAGING_BUFFER_BYTES_V4: u32 = 64 * 1024;

/// `PagingBufferSize` reported by the WDDM 1.2/1.3 `QUERYSEGMENT3` surface and
/// by the legacy `QUERYSEGMENT` fallback.
///
/// ⚠ DELIBERATELY DIFFERENT from [`PAGING_BUFFER_BYTES_V4`], and NOT reconciled
/// here. Naming the two makes the divergence visible and a future reconciliation
/// one edit; changing either value is a behaviour change on the WDDM 1.3
/// recovery surface and needs its own evidence, which this tranche does not
/// have. Which surface serves which build is documented on `query_segments3`.
const PAGING_BUFFER_BYTES_LEGACY: u32 = 10 * 4096;

/// Which union member of a `DXGK_SEGMENTDESCRIPTOR4` carries CPU access.
///
/// R1006. `CpuTranslatedAddress` and `CpuHostAperture` SHARE a union, so
/// writing both is not "two flags set" -- it is one silently overwriting the
/// other. That exclusivity used to be maintained by hand, with the condition
/// `flags & 0x08 != 0 && flags & 0x02 == 0` at the single site that knew about
/// it. As an enum, which member gets written is decided BY CONSTRUCTION and
/// there is no expressible way to write both.
///
/// This does NOT make the bindgen union writes safe -- the layout is a WDK
/// header property no Rust type can assert -- and it is separate from the
/// FLAG bits, which stay independently settable so an arbitrary `BarSegFlags`
/// value still produces byte-identical output.
#[derive(Clone, Copy)]
enum CpuAccess {
    /// Nothing written; the union stays zeroed.
    None,
    /// `CpuTranslatedAddress.QuadPart = gpa`.
    Translated(u64),
    /// `CpuHostAperture = { PhysicalAddress: gpa, SizeInPages: pages }`.
    HostAperture { gpa: u64, pages: u32 },
}

/// Aperture segments redirect system-memory MDLs; memory segments hold bits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SegmentKind {
    Aperture,
    Memory,
}

/// One segment descriptor, independent of which bindgen generation carries it.
///
/// The three aperture writers differed ONLY in the descriptor type -- identical
/// flags, identical base, size and commit limit -- and
/// `write_bar_knob_descriptor` at its default `BarSegFlags = 0x1C` emits a
/// descriptor byte-identical to `write_cpu_host_memory_descriptor`. One spec,
/// three renderers.
#[derive(Clone, Copy)]
struct SegmentDescriptorSpec {
    base: i64,
    size: SIZE_T,
    commit_limit: SIZE_T,
    kind: SegmentKind,
    cache_coherent: bool,
    direct_flip: bool,
    cpu_visible: bool,
    supports_cpu_host_aperture: bool,
    supports_cached_cpu_host_aperture: bool,
    populated_from_system_memory: bool,
    application_target: bool,
    local_budget_group: bool,
    /// `NonLocalBudgetGroup` (bit 20). Rendered by [`Self::write_into_v4`] only.
    nonlocal_budget_group: bool,
    cpu_access: CpuAccess,
}

impl SegmentDescriptorSpec {
    /// The viogpu3d-style linear aperture (paging-buffer host).
    ///
    /// CpuVisible is deliberately 0: an aperture holds no bits (viogpu3d :558),
    /// and a linear aperture redirects system-memory MDLs through
    /// MAP_APERTURE_SEGMENT instead of exposing device memory.
    const fn aperture(direct_flip: bool) -> Self {
        Self {
            base: APERTURE_BASE_ADDRESS,
            size: APERTURE_SEGMENT_SIZE,
            commit_limit: APERTURE_SEGMENT_SIZE,
            kind: SegmentKind::Aperture,
            cache_coherent: true,
            direct_flip,
            cpu_visible: false,
            supports_cpu_host_aperture: false,
            supports_cached_cpu_host_aperture: false,
            populated_from_system_memory: false,
            application_target: false,
            local_budget_group: false,
            nonlocal_budget_group: false,
            cpu_access: CpuAccess::None,
        }
    }

    /// A MEMORY segment whose backing lives at `base` (guest-physical) for
    /// `len` bytes, exposed through WDDM's CPU host aperture rather than the
    /// legacy CpuVisible direct-BAR path.
    ///
    /// CpuVisible deliberately stays 0. If it is set, dxgkrnl treats the union
    /// as CpuTranslatedAddress and does not create the CPU-host-aperture segment
    /// attributes VidMm needs for paging-process page tables: `GetCpuVisibleAddress`
    /// accepts the internal segment attribute only for a CPU-host-aperture
    /// segment (bit 13).
    fn cpu_host_memory(base: u64, len: u64) -> Self {
        Self {
            base: 0,
            size: len as SIZE_T,
            commit_limit: len as SIZE_T,
            kind: SegmentKind::Memory,
            cache_coherent: true,
            direct_flip: false,
            cpu_visible: false,
            supports_cpu_host_aperture: true,
            supports_cached_cpu_host_aperture: true,
            populated_from_system_memory: false,
            application_target: false,
            local_budget_group: false,
            nonlocal_budget_group: false,
            cpu_access: CpuAccess::HostAperture {
                gpa: base,
                pages: (len / 4096).min(u32::MAX as u64) as u32,
            },
        }
    }

    /// The fully knob-driven BAR descriptor. The bit ladder and its union
    /// special case exist HERE and nowhere else.
    ///
    ///   bit0 Aperture   bit1 CpuVisible(CpuTranslatedAddress=gpa)
    ///   bit2 CacheCoherent    bit3 SupportsCpuHostAperture
    ///   bit4 SupportsCachedCpuHostAperture   bit5 DirectFlip
    ///   bit6 PopulatedFromSystemMemory
    fn from_bar_flags(
        flags: u32,
        gpu_base: u64,
        gpa: u64,
        len: u64,
        cpu_aperture_len: u64,
        application_target: bool,
    ) -> Self {
        Self {
            base: gpu_base as i64,
            size: len as SIZE_T,
            commit_limit: len as SIZE_T,
            kind: if flags & 0x01 != 0 {
                SegmentKind::Aperture
            } else {
                SegmentKind::Memory
            },
            cache_coherent: flags & 0x04 != 0,
            direct_flip: flags & 0x20 != 0,
            cpu_visible: flags & 0x02 != 0,
            supports_cpu_host_aperture: flags & 0x08 != 0,
            supports_cached_cpu_host_aperture: flags & 0x10 != 0,
            // The CPU-host aperture is only a mapping window into the Venus
            // device-memory segment; it does not make the whole segment system
            // memory. Leaving this clear is what makes Windows count the
            // reported capacity as dedicated video memory.
            populated_from_system_memory: flags & 0x40 != 0,
            application_target,
            // ApplicationTarget enrolls the segment in process budgeting;
            // LocalBudgetGroup classifies its residency as local video
            // memory. A dedicated Helios heap needs both.
            local_budget_group: application_target,
            nonlocal_budget_group: false,
            // CpuVisible claims the union first; the host aperture only gets it
            // when CpuVisible did not. This is the one condition the old code
            // spelled out inline, and the reason `CpuAccess` is an enum.
            cpu_access: if flags & 0x02 != 0 {
                CpuAccess::Translated(gpa)
            } else if flags & 0x08 != 0 {
                CpuAccess::HostAperture {
                    gpa,
                    pages: (cpu_aperture_len / 4096).min(u32::MAX as u64) as u32,
                }
            } else {
                CpuAccess::None
            },
        }
    }

    /// Render into a `DXGK_QUERYSEGMENTOUT4` descriptor -- the only generation
    /// that can express CPU access at all.
    ///
    /// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR4`.
    unsafe fn write_into_v4(self, seg: *mut DXGK_SEGMENTDESCRIPTOR4) {
        unsafe {
            core::ptr::write_bytes(seg as *mut u8, 0, size_of::<DXGK_SEGMENTDESCRIPTOR4>());
            let s = &mut *seg;
            s.BaseAddress.QuadPart = self.base;
            {
                let f = &mut s.Flags.__bindgen_anon_1.__bindgen_anon_1;
                if self.kind == SegmentKind::Aperture {
                    f.set_Aperture(1);
                }
                if self.cpu_visible {
                    f.set_CpuVisible(1);
                }
                if self.cache_coherent {
                    f.set_CacheCoherent(1);
                }
                if self.supports_cpu_host_aperture {
                    f.set_SupportsCpuHostAperture(1);
                }
                if self.supports_cached_cpu_host_aperture {
                    f.set_SupportsCachedCpuHostAperture(1);
                }
                if self.direct_flip {
                    f.set_DirectFlip(1);
                }
                if self.populated_from_system_memory {
                    f.set_PopulatedFromSystemMemory(1);
                }
                if self.application_target {
                    f.set_ApplicationTarget(1);
                }
                if self.local_budget_group {
                    f.set_LocalBudgetGroup(1);
                }
                if self.nonlocal_budget_group {
                    f.set_NonLocalBudgetGroup(1);
                }
            }
            match self.cpu_access {
                CpuAccess::None => {}
                CpuAccess::Translated(gpa) => {
                    (*s.__bindgen_anon_1.CpuTranslatedAddress.as_mut()).QuadPart = gpa as i64;
                }
                CpuAccess::HostAperture { gpa, pages } => {
                    *s.__bindgen_anon_1.CpuHostAperture.as_mut() = DXGK_CPUHOSTAPERTURE {
                        PhysicalAddress: gpa,
                        SizeInPages: pages,
                    };
                }
            }
            s.Size = self.size;
            s.CommitLimit = self.commit_limit;
        }
    }

    /// Render into a WDDM 1.2/1.3 `DXGK_QUERYSEGMENTOUT3` descriptor.
    ///
    /// ⚠ `DXGK_SEGMENTDESCRIPTOR3` cannot express a CPU-host-aperture segment at
    /// all -- there is no such union member -- so `cpu_access`, `cpu_visible`
    /// and `populated_from_system_memory` have NO representation here and are
    /// dropped. That is sound only because the only spec this generation ever
    /// receives is [`SegmentDescriptorSpec::aperture`], on which all three are
    /// false/None. It is a documented mapping, NOT a claimed invariant: the type
    /// system does not enforce it, which is why it is written down.
    ///
    /// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR3`.
    unsafe fn write_into_v3(self, seg: *mut DXGK_SEGMENTDESCRIPTOR3) {
        unsafe {
            core::ptr::write_bytes(seg as *mut u8, 0, size_of::<DXGK_SEGMENTDESCRIPTOR3>());
            let s = &mut *seg;
            let f = &mut s.Flags.__bindgen_anon_1.__bindgen_anon_1;
            if self.kind == SegmentKind::Aperture {
                f.set_Aperture(1);
            }
            if self.cache_coherent {
                f.set_CacheCoherent(1);
            }
            if self.direct_flip {
                f.set_DirectFlip(1);
            }
            s.BaseAddress.QuadPart = self.base;
            s.Size = self.size;
            s.CommitLimit = self.commit_limit;
        }
    }

    /// Render into the legacy `DXGK_QUERYSEGMENTOUT` descriptor used if dxgkrnl
    /// falls back from QUERYSEGMENT3. Same limits as [`Self::write_into_v3`].
    ///
    /// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR`.
    unsafe fn write_into_legacy(self, seg: *mut DXGK_SEGMENTDESCRIPTOR) {
        unsafe {
            core::ptr::write_bytes(seg as *mut u8, 0, size_of::<DXGK_SEGMENTDESCRIPTOR>());
            let s = &mut *seg;
            let f = &mut s.Flags.__bindgen_anon_1.__bindgen_anon_1;
            if self.kind == SegmentKind::Aperture {
                f.set_Aperture(1);
            }
            if self.cache_coherent {
                f.set_CacheCoherent(1);
            }
            if self.direct_flip {
                f.set_DirectFlip(1);
            }
            s.BaseAddress.QuadPart = self.base;
            s.Size = self.size;
            s.CommitLimit = self.commit_limit;
        }
    }
}

/// Write the viogpu3d-style linear aperture descriptor (paging-buffer host).
/// `budget_groups` ([`nv_budget_groups`]) puts it in the non-local budget group.
/// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR4`.
unsafe fn write_aperture_descriptor(
    seg: *mut DXGK_SEGMENTDESCRIPTOR4,
    knobs: &AdapterKnobs,
    budget_groups: bool,
) {
    let mut spec = SegmentDescriptorSpec::aperture(knobs.direct_flip);
    spec.application_target = aperture_application_target();
    spec.nonlocal_budget_group = budget_groups;
    unsafe { spec.write_into_v4(seg) };
}

/// Knob `NvBudgetGrp` (REG_DWORD, default 1, NVIDIA personality only): the VidMm budget
/// groups. dxgmms2 puts a segment in budget group 0 (LOCAL) only with `LocalBudgetGroup`, in
/// group 1 (NON_LOCAL) only with `NonLocalBudgetGroup`, and otherwise in none. With no
/// `NonLocalBudgetGroup` segment at all it makes LOCAL a system-memory group (half of the
/// guest's RAM) and never initialises NON_LOCAL, so DXGI reports a LOCAL budget unrelated to
/// the card and a NON_LOCAL budget of 0; and `VerifyBudgetGroups` refuses an allocation whose
/// segment set mixes grouped and ungrouped segments, so the flags go on every segment
/// together. 1: the aperture is `NonLocalBudgetGroup`, the memory segment (BAR, or the
/// paging-RAM segment of the `BarSegMode=0` shape) `LocalBudgetGroup`. 0 keeps the ungrouped
/// flags. Ignored without [`caller_stride_honoured`]: the memory segment's flags do not reach VidMm
/// then, LOCAL has size 0 and dxgmms2's commit telemetry divides by it (0x7E). Read at each QUERYSEGMENT4 (AddAdapter); `NvBudgetGrpOn` mirrors the effective
/// value (written only in the NVIDIA personality). A rejected flag would fail AddAdapter
/// (Code 43): set the value to 0 offline to recover.
///
/// QUERYSEGMENT3 and the legacy QUERYSEGMENT do not carry the groups: the NVIDIA
/// personality reports WDDM 3.2, which dxgkrnl queries with QUERYSEGMENT4 only.
///
/// Split test values: 2 = only the aperture's `NonLocalBudgetGroup`, 4 = only the memory
/// segment's `LocalBudgetGroup` (each half alone).
/// `NvBudgetGrpOn` records bit 0 = aperture group, bit 1 = memory group.
/// Returns (aperture group, memory segment group).
fn nv_budget_groups() -> (bool, bool) {
    if !crate::ddi::wddm_surface::nvidia_selected() || !caller_stride_honoured() {
        return (false, false);
    }
    let knob = crate::diag::read_config_dword(crate::diag::KnobName::new(b"NvBudgetGrp"), 1);
    let (aperture, memory) = match knob {
        0 => (false, false),
        2 => (true, false),
        4 => (false, true),
        _ => (true, true),
    };
    crate::diag::record_named_bytes(b"NvBudgetGrpOn", u32::from(aperture) | u32::from(memory) << 1);
    (aperture, memory)
}

/// Test knob `NvApBudget` (default 0, NVIDIA personality only): 1 marks the
/// aperture segment `ApplicationTarget`, so dxgkrnl budgets non-local memory for
/// applications. Without it `D3DKMTQueryVideoMemoryInfo(NON_LOCAL).Budget` is 0
/// and the Vulkan ICD reports heap 1 (8 GiB of system memory) with a 0-byte
/// VK_EXT_memory_budget budget (`vk_memory_probe`, 405.300). Read at each
/// QUERYSEGMENT (AddAdapter); `NvApBudgetOn` mirrors it. A rejected flag would
/// fail AddAdapter (Code 43): remove the value offline to recover.
fn aperture_application_target() -> bool {
    if !crate::ddi::wddm_surface::nvidia_selected() {
        return false;
    }
    let on = crate::diag::read_config_dword(crate::diag::KnobName::new(b"NvApBudget"), 0) != 0;
    crate::diag::record_named_bytes(b"NvApBudgetOn", u32::from(on));
    on
}

/// The same aperture, for WDDM 1.2/1.3 `DXGK_QUERYSEGMENTOUT3`.
/// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR3`.
unsafe fn write_aperture_descriptor3(seg: *mut DXGK_SEGMENTDESCRIPTOR3, knobs: &AdapterKnobs) {
    unsafe { SegmentDescriptorSpec::aperture(knobs.direct_flip).write_into_v3(seg) };
}

/// The same aperture again, for the legacy `DXGK_QUERYSEGMENTOUT` dxgkrnl falls
/// back to from QUERYSEGMENT3.
/// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR`.
unsafe fn write_aperture_descriptor_legacy(seg: *mut DXGK_SEGMENTDESCRIPTOR, knobs: &AdapterKnobs) {
    unsafe { SegmentDescriptorSpec::aperture(knobs.direct_flip).write_into_legacy(seg) };
}

/// Write a MEMORY descriptor (`Aperture=0`, holds bits) whose backing lives at
/// `base` (guest-physical) for `len` bytes.
/// `budget_groups` ([`nv_budget_groups`]) puts it in the local budget group.
/// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR4`.
unsafe fn write_cpu_host_memory_descriptor(
    seg: *mut DXGK_SEGMENTDESCRIPTOR4,
    base: u64,
    len: u64,
    budget_groups: bool,
) {
    let mut spec = SegmentDescriptorSpec::cpu_host_memory(base, len);
    spec.local_budget_group |= budget_groups;
    unsafe { spec.write_into_v4(seg) };
}

/// BAR descriptor, FULLY KNOB-DRIVEN (AddAdapter shape bisect: both the
/// classic-CpuVisible and CpuHostAperture shapes were rejected identically, as
/// were 64 MiB and RAM-backed variants -- the remaining hypotheses are flag
/// combinations and GPU-physical BaseAddress overlap with segment 2, and each
/// compiled-in variant costs an owner reboot; registry knobs + devcon restart
/// cost nothing).
///
///   `BarSegFlags` (REG_DWORD, default 0x1C = CacheCoherent |
///                  SupportsCpuHostAperture | SupportsCachedCpuHostAperture)
///   `BarSegBaseMB` (REG_DWORD, default 0): GPU-physical BaseAddress in MiB for
///     the legacy topology. The opt-in larger-capacity shape uses a fixed
///     non-overlap base above the paging aperture.
///
/// The bit ladder itself lives on [`SegmentDescriptorSpec::from_bar_flags`].
///
/// Pure: the flag word and base come from the [`AdapterKnobs`] snapshot, and the
/// `BarF`/`BarB` breadcrumbs are written once in `AdapterKnobs::read_at_start`.
/// This function used to do two blocking registry READS and two ungated registry
/// WRITES on every descriptor write.
///
/// SAFETY: `seg` points to a writable `DXGK_SEGMENTDESCRIPTOR4`.
unsafe fn write_bar_knob_descriptor(
    seg: *mut DXGK_SEGMENTDESCRIPTOR4,
    gpa: u64,
    gpu_base: u64,
    len: u64,
    cpu_aperture_len: u64,
    knobs: &AdapterKnobs,
    budget_groups: bool,
) {
    let mut spec = SegmentDescriptorSpec::from_bar_flags(
        knobs.bar_seg_flags,
        gpu_base,
        gpa,
        len,
        cpu_aperture_len,
        super::bar_segment::vidmm_vram_size(knobs).is_some(),
    );
    // With the budget groups (`NvBudgetGrp`) the memory segment is in the local group
    // whatever its reported capacity, not only with a `VidMmVramMB` capacity.
    spec.local_budget_group |= budget_groups;
    unsafe { spec.write_into_v4(seg) };
}

/// `SegStride` (REG_DWORD, default 1 in the NVIDIA personality, else 0): place the segment
/// descriptors with the caller's stride, so that VidMm sees the memory segment's real flags. It
/// then calls MapCpuHostAperture for native allocations, and a refusal there is a 0x10E bugcheck.
fn caller_stride_honoured() -> bool {
    let default = u32::from(crate::ddi::wddm_surface::nvidia_selected());
    crate::diag::read_config_dword(crate::diag::KnobName::new(b"SegStride"), default) != 0
}

/// The element size of dxgkrnl's `pSegmentDescriptor` array.
///
/// On the descriptor pass the caller states it in `SegmentDescriptorStride`; a value at
/// least as large as the WDK structure (and small enough to be a structure size) is used
/// as it is. The count pass passes 0, and so may an older dxgkrnl: both get the WDK size.
fn segment_descriptor_stride(caller_stride: usize, descriptor_pass: bool) -> usize {
    let own = size_of::<DXGK_SEGMENTDESCRIPTOR4>();
    let stride = if caller_stride_honoured() && descriptor_pass && (own..=4 * own).contains(&caller_stride) {
        caller_stride
    } else {
        own
    };
    if descriptor_pass {
        MEMORY_SEGMENT_FLAGS_SEEN.store(stride != own, Ordering::Relaxed);
    }
    stride
}

/// Whether VidMm sees the memory segment's real flags (the descriptors were placed with the
/// caller's stride, `SegStride`), `SupportsCpuHostAperture` among them.
static MEMORY_SEGMENT_FLAGS_SEEN: AtomicBool = AtomicBool::new(false);

pub(crate) fn memory_segment_flags_seen() -> bool {
    MEMORY_SEGMENT_FLAGS_SEEN.load(Ordering::Relaxed)
}

unsafe fn query_segments(adapter: &AdapterContext, args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_QUERYSEGMENTOUT4>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    let knobs = adapter.knobs();
    // The host-visible BAR window backs the CPU-visible memory segment.
    let window = adapter.with_virtio(|v| v.host_visible()).ok().flatten();
    crate::diag::record(if window.is_some() {
        0x0900_0001
    } else {
        0x0900_0000
    });

    // SAFETY: pOutputData points to a writable DXGK_QUERYSEGMENTOUT4 of
    // sufficient size, checked above.
    let out = unsafe { &mut *(args.pOutputData as *mut DXGK_QUERYSEGMENTOUT4) };
    let descriptors = out.pSegmentDescriptor;
    // `SegmentDescriptorStride` is an INPUT on the descriptor pass: dxgmms2 allocates the
    // array with its own element size, passes that size here and walks the array with it,
    // whatever the driver writes back. Its element (0x68 bytes on 26100.9711) is larger
    // than the WDK's `DXGK_SEGMENTDESCRIPTOR4` (0x60), so every descriptor after the first
    // must be placed with the caller's stride, not with `size_of`.
    let caller_stride = out.SegmentDescriptorStride as usize;
    unsafe {
        core::ptr::write_bytes(
            out as *mut _ as *mut u8,
            0,
            size_of::<DXGK_QUERYSEGMENTOUT4>(),
        );
    }

    out.pSegmentDescriptor = descriptors;
    let stride = segment_descriptor_stride(caller_stride, !descriptors.is_null());
    out.SegmentDescriptorStride = stride as u64;
    crate::diag::record_named_bytes(b"SegStrideEf", stride as u32);
    out.PagingBufferSize = PAGING_BUFFER_BYTES_V4;
    out.PagingBufferPrivateDataSize = 0;

    // The table is BUILT IN StartDevice (`build_segment_table`) and only
    // RENDERED here. It used to be synthesized from live adapter state on every
    // call, independently of the `adapter.bar_segment` three other subsystems
    // read, and the two could disagree (k-capsescape-04).
    //
    // `None` means StartDevice has not published one. Not reachable in practice
    // — a DiagLevel=1 ring shows StartDevice completing before the first
    // QueryAdapterInfo — but handled explicitly, falling back to the same
    // aperture-only shape the no-BAR baseline emits. NbSegment = 0 is a shape
    // this driver has never booted and must never be emitted.
    let table = adapter
        .segment_table()
        .unwrap_or(crate::ddi::segment_table::SegmentTable::APERTURE_ONLY);

    crate::diag::record(if descriptors.is_null() {
        0x0901_0000
    } else {
        0x0901_0001
    });
    crate::diag::record(if adapter.paging_ram().is_some() {
        0x0902_0001
    } else {
        0x0902_0000
    });
    crate::diag::record(if table.bar_seg_id().is_some() {
        0x0905_0001
    } else {
        0x0905_0000
    });

    out.NbSegment = table.len();
    out.PagingBufferSegmentId = gpummu::APERTURE_SEGMENT_ID;

    if descriptors.is_null() {
        // Call 1 of the two-call protocol: report the count only. Latch it, so
        // the descriptor pass has a bound that came from what we actually told
        // dxgkrnl rather than from a recount.
        adapter.latch_reported_segment_count(table.len());
    } else {
        // Only dxgkrnl knows how many descriptor slots it allocated, and it
        // allocated the count we reported on the NULL call. Clamp to that rather
        // than to a fresh `table.len()`: with an immutable post-StartDevice table
        // the two agree, and this counter is what keeps that true.
        let reported = adapter.reported_segment_count();
        let writable = table.len().min(reported);
        // One read for the whole table: the groups must agree across its segments.
        let (aperture_group, memory_group) = nv_budget_groups();
        if writable != table.len() {
            crate::diag::fault(crate::diag::FaultCounter::SegCntMis, table.len());
        }
        for (seg_id, spec) in table.iter() {
            let idx = seg_id - 1;
            if idx >= writable {
                break;
            }
            // SAFETY: `descriptors` is dxgkrnl's array of `SegmentDescriptorStride`
            // -sized slots, and `idx < writable <= reported` — the count reported
            // on the descriptor-NULL call, which is the number of slots dxgkrnl
            // allocated. NOT "by construction": that was the premise the previous
            // comment asserted without establishing.
            let d = unsafe {
                (descriptors as *mut u8).add(idx as usize * stride) as *mut DXGK_SEGMENTDESCRIPTOR4
            };
            match spec {
                crate::ddi::segment_table::SegmentSpec::Aperture => unsafe {
                    write_aperture_descriptor(d, &knobs, aperture_group)
                },
                crate::ddi::segment_table::SegmentSpec::RamCpuHost { base, size } => {
                    crate::diag::record(0x0903_0000 | (((base >> 12) as u32) & 0xFFFF));
                    crate::diag::record(0x0904_0000 | (((size >> 12) as u32) & 0xFFFF));
                    // SAFETY: d is a writable descriptor slot (above).
                    unsafe { write_cpu_host_memory_descriptor(d, base, size, memory_group) };
                }
                crate::ddi::segment_table::SegmentSpec::Bar {
                    gpa,
                    gpu_base,
                    size,
                    cpu_aperture_size,
                    ..
                } => {
                    crate::diag::record(0x0906_0000 | (((size >> 20) as u32) & 0xFFFF));
                    // Knob-driven descriptor (BarSegFlags/BarSegBaseMB). The
                    // production shape is CpuHostAperture-like:
                    // DxgkDdiMapCpuHostAperture maps each allocation's venus blob
                    // at the dxgkrnl-chosen aperture offset within this window.
                    // SAFETY: d is a writable descriptor slot (above).
                    unsafe {
                        write_bar_knob_descriptor(
                            d,
                            gpa,
                            gpu_base,
                            size,
                            cpu_aperture_size,
                            &knobs,
                            memory_group,
                        )
                    };
                }
            }
        }
    }

    crate::diag::record(0x0900_0002 | (out.NbSegment << 8));
    STATUS_SUCCESS
}

/// `DXGKQAITYPE_QUERYSEGMENT3` -- the WDDM 1.2/1.3 segment surface.
///
/// R1015: WHICH GENERATION SERVES WHICH SURFACE. dxgkrnl asks for exactly one
/// of the three, chosen from the WDDM interface version the adapter advertises
/// in `DXGK_DRIVERCAPS` (`WddmSurface`, T4b/R701), and the dispatcher at the
/// top of this file routes each to its own responder:
///
///   `QUERYSEGMENT4` -> `query_segments`        the production 3.2 surface
///   `QUERYSEGMENT3` -> this, WDDM 1.2/1.3
///   `QUERYSEGMENT`  -> `query_segments_legacy`, dxgkrnl's own fallback
///
/// ⚠ NEITHER OF THE TWO OLDER RESPONDERS MAY BE DELETED, and the review's
/// stated reason for that no longer applies: it argues from flipping a
/// `RAISE_WDDM_3_2_GPUMMU = false` recovery lever, and T4b/R701 replaced that
/// lever with `WddmSurface`, so there is nothing to flip. The reason now is
/// simply that the surface dxgkrnl asks for is ITS choice, not ours -- lowering
/// `WddmSurface` (the documented way to get a WDDM 1.3 adapter back for
/// bisection) makes it ask for QUERYSEGMENT3, and the legacy responder is the
/// fallback dxgkrnl reaches for on its own. Returning an unhandled status from
/// either is a bind failure with no diagnostic.
///
/// Whether the production 2.1/3.2 surface EVER takes these paths is not
/// established: the `0x0912_*` / `0x0913_*` records that would show it are
/// `diag::record`, i.e. DiagLevel-gated, and DiagLevel is cached at driver
/// load, so answering it needs a DiagLevel=1 boot. Recorded as owed rather
/// than assumed either way.
unsafe fn query_segments3(adapter: &AdapterContext, args: &DXGKARG_QUERYADAPTERINFO) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_QUERYSEGMENTOUT3>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    let out = unsafe { &mut *(args.pOutputData as *mut DXGK_QUERYSEGMENTOUT3) };
    let descriptors = out.pSegmentDescriptor;
    unsafe {
        core::ptr::write_bytes(
            out as *mut _ as *mut u8,
            0,
            size_of::<DXGK_QUERYSEGMENTOUT3>(),
        );
    }
    out.pSegmentDescriptor = descriptors;

    crate::diag::record(if descriptors.is_null() {
        0x0913_0000
    } else {
        0x0913_0001
    });

    out.NbSegment = 1;
    if descriptors.is_null() {
        // Segment queries are a two-call protocol. On the first call dxgkrnl
        // passes pSegmentDescriptor = NULL and the driver must report only the
        // segment count; paging-buffer fields are valid only with descriptors.
        return STATUS_SUCCESS;
    }

    out.PagingBufferSegmentId = gpummu::APERTURE_SEGMENT_ID;
    out.PagingBufferSize = PAGING_BUFFER_BYTES_LEGACY;
    out.PagingBufferPrivateDataSize = 0;

    unsafe { write_aperture_descriptor3(descriptors, &adapter.knobs()) };

    STATUS_SUCCESS
}

unsafe fn query_segments_legacy(
    adapter: &AdapterContext,
    args: &DXGKARG_QUERYADAPTERINFO,
) -> NTSTATUS {
    if (args.OutputDataSize as usize) < size_of::<DXGK_QUERYSEGMENTOUT>() {
        return STATUS_BUFFER_TOO_SMALL;
    }

    let out = unsafe { &mut *(args.pOutputData as *mut DXGK_QUERYSEGMENTOUT) };
    let descriptors = out.pSegmentDescriptor;
    unsafe {
        core::ptr::write_bytes(
            out as *mut _ as *mut u8,
            0,
            size_of::<DXGK_QUERYSEGMENTOUT>(),
        );
    }
    out.pSegmentDescriptor = descriptors;

    crate::diag::record(if descriptors.is_null() {
        0x0912_0000
    } else {
        0x0912_0001
    });

    out.NbSegment = 1;
    if descriptors.is_null() {
        // Same two-call contract as QUERYSEGMENT3: first call reports only
        // NbSegment, second call supplies pSegmentDescriptor and gets details.
        return STATUS_SUCCESS;
    }

    out.PagingBufferSegmentId = gpummu::APERTURE_SEGMENT_ID;
    out.PagingBufferSize = PAGING_BUFFER_BYTES_LEGACY;
    out.PagingBufferPrivateDataSize = 0;

    unsafe { write_aperture_descriptor_legacy(descriptors, &adapter.knobs()) };

    STATUS_SUCCESS
}

/// `DxgkDdiGetNodeMetadata` — describe GPU engine node `node_ordinal`.
///
/// Unlike the other Phase-1.5 stubs this has a real body: Dxgkrnl enumerates
/// engine nodes during adapter bring-up starting at ordinal 0, and MSDN requires
/// every call for a *valid* ordinal to succeed — `STATUS_NOT_IMPLEMENTED` is not
/// an allowed return and would leave the device in an error state. We expose a
/// single symmetric 3D engine node (ordinal 0); the node count is implicit (1).
pub unsafe extern "C" fn dxgkddi_get_node_metadata(
    _h_adapter: IN_CONST_HANDLE,
    node_ordinal: UINT,
    get_node_metadata: OUT_PDXGKARG_GETNODEMETADATA,
) -> NTSTATUS {
    // DIAG: log node-metadata enumeration during AddAdapter.
    crate::diag::record(0x0300_0000 | (node_ordinal & 0xFFFF));
    // Node 0, and node 1 with `D3d12Node`; any other ordinal is out of range.
    if get_node_metadata.is_null() || !crate::virtio::gpu::wddm_node_valid(node_ordinal) {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: non-null per the check above; Dxgkrnl provides a writable
    // DXGK_NODEMETADATA (DXGKARG_GETNODEMETADATA is an alias for it).
    let node = unsafe { &mut *get_node_metadata };
    unsafe {
        core::ptr::write_bytes(node as *mut _ as *mut u8, 0, size_of::<DXGK_NODEMETADATA>());
    }
    if crate::ddi::wddm_surface::nvidia_selected() {
        // NVIDIA personality: NVIDIA's captured 16-node topology. `wddm_node_valid`
        // above already admits all 16 (WDDM_NODE_COUNT was set from the same table).
        let Some(desc) = helios_kmd_logic::hws::nvidia_node(node_ordinal) else {
            return STATUS_INVALID_PARAMETER;
        };
        node.EngineType = desc.engine_type as DXGK_ENGINE_TYPE::Type;
        // DXGK_NODEMETADATA is packed: write the name through an unaligned raw pointer.
        let name = core::ptr::addr_of_mut!(node.FriendlyName) as *mut WCHAR;
        for (i, ch) in desc.name.bytes().take(31).enumerate() {
            // SAFETY: i < 31 < 32 elements of the zeroed FriendlyName array.
            unsafe { name.add(i).write_unaligned(WCHAR::from(ch)) };
        }
        node.Flags.__bindgen_anon_1.Value = desc.flags;
        node.GpuMmuSupported = 1;
        node.IoMmuSupported = 0;
        return STATUS_SUCCESS;
    }
    node.EngineType = DXGK_ENGINE_TYPE::DXGK_ENGINE_TYPE_3D;
    // The node memory model must match the DRIVERCAPS surface, so it reads the same
    // value: a GpuMmu level advertises the GPU-virtual-addressing model, WDDM 1.3
    // stays at the viogpu3d-style surface with no explicit memory model. GpuMmu and
    // IoMmu are mutually exclusive.
    node.GpuMmuSupported = BOOLEAN::from(surface().gpu_mmu());
    node.IoMmuSupported = 0;
    // WDK requires an empty FriendlyName for standard engines such as 3D;
    // custom names are for DXGK_ENGINE_TYPE_OTHER. Flags stay zeroed.
    STATUS_SUCCESS
}
