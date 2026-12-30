//! GDI hardware acceleration limited to what the KMD executes (`GdiAccel`, lane F fallback A):
//! the I/O half of the caps and of `DxgkDdiRenderKm`. The pure rules are
//! `helios_kmd_logic::gdi_accel`; the executor is `ddi/gdi_exec.rs`; the design, the sources and
//! the hardware procedure are `docs/vram-redirection.md` section 10.
//!
//! KNOB. `GdiAccel` (read with the other caps knobs at AddAdapter and StartDevice, `AdapterKnobs`).
//! Anything but 1: the reported `PresentationCaps` word is 0 exactly as before, `on()` is one
//! relaxed load that answers false, `DxgkDdiRenderKm` keeps its pass-through body, nothing is
//! counted or written.
//!
//! WITH THE KNOB AT 1: the caps word of `gdi_accel::ACCEL_CAPS` is reported, so Windows may move
//! GDI redirection to GDI `TEXTURE` surfaces and send GDI operations as kernel-mode command
//! buffers. Every `DxgkDdiRenderKm` buffer is parsed, each command's surfaces are resolved through
//! the allocation list and classified (VRAM with `RedirVram`, a KMD standard buffer reachable by
//! the CPU, or unreachable), the engine is planned, the sub-rectangles are materialised, and the
//! whole buffer becomes one job of `ddi/gdi_exec.rs`, named in the DMA buffer's private data; the
//! referenced allocations go into the output patch list and a 16-byte marker is the DMA buffer.
//! SubmitCommand admits the job and gates the fence on it; the HPD worker executes it.
//!
//! IRQL. `DxgkDdiRenderKm` is PASSIVE (WDK), so the registry mirrors may be written from it
//! (throttled); nothing here is touched at DISPATCH.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

use alloc::vec::Vec;

use helios_kmd_logic::gdi_accel::{self as ga, Cmd, Rect, Surface, SurfaceClass};

use crate::adapter::AdapterContext;
use crate::ddi::gdi_exec as gx;
use crate::dxgk::*;

// ---- counters (`helios_kmd_logic::gdi_accel::COUNTERS`, written here and in `gdi_exec.rs`) ------

static ON: AtomicU32 = AtomicU32::new(0);
static CAPS: AtomicU32 = AtomicU32::new(0);
static CMD_N: AtomicU32 = AtomicU32::new(0);
static OP_N: AtomicU32 = AtomicU32::new(0);
static BAD: AtomicU32 = AtomicU32::new(0);
static BAD_WHY: AtomicU32 = AtomicU32::new(0);
/// Final commands taken short: `CommandSize` past the buffer's end, the arm complete (`Parser::tail_cut`).
static TAIL_CUT: AtomicU32 = AtomicU32::new(0);
static OP_MASK: AtomicU32 = AtomicU32::new(0);
/// Entries into `DxgkDdiRenderKm` / `DxgkDdiRenderGdi` with the knob on, before any parsing.
static RK_IN: AtomicU32 = AtomicU32::new(0);
static RG_IN: AtomicU32 = AtomicU32::new(0);
/// `DxgkDdiCreateDevice` with `GdiDevice`, `DxgkDdiCreateContext` with `GdiContext` (the knob on
/// or not: counted always, mirrored with the knob on), and the last GDI context's raw flags.
static DEV_N: AtomicU32 = AtomicU32::new(0);
static CTX_N: AtomicU32 = AtomicU32::new(0);
static CTX_FLAGS: AtomicU32 = AtomicU32::new(0);
/// Submissions on a GDI context (knob on), private records decoded there, jobs claimed by context
/// instead (record missing), and the private sizes seen: RenderGdi/RenderKm's in the low 16 bits,
/// SubmitCommand's in the high 16; SubmitCommand's UMD prefix size.
static SUB_N: AtomicU32 = AtomicU32::new(0);
/// Unreachable surfaces resolved, the last one's identity word and extent.
static UNR_N: AtomicU32 = AtomicU32::new(0);
/// Foreign NVK images resolved (copy-engine sources).
static FGN_N: AtomicU32 = AtomicU32::new(0);
/// Commands dropped because a foreign image is in them other than as a SRCCOPY source, and the last
/// one's signature (opcode | foreign dst << 8 | foreign src << 9 | rop << 16).
static FGN_DROP: AtomicU32 = AtomicU32::new(0);
static FGN_OP: AtomicU32 = AtomicU32::new(0);
static UNR_K: AtomicU32 = AtomicU32::new(0);
static UNR_WH: AtomicU32 = AtomicU32::new(0);
static PRV_OK: AtomicU32 = AtomicU32::new(0);
static CTX_CLAIM: AtomicU32 = AtomicU32::new(0);
static PRV_SZ: AtomicU32 = AtomicU32::new(0);
static PRV_UMD: AtomicU32 = AtomicU32::new(0);

/// The GDI contexts alive (their `hContext` values), for SubmitCommand's by-context claim.
const GDI_CTX_SLOTS: usize = 32;
static GDI_CTX: [core::sync::atomic::AtomicUsize; GDI_CTX_SLOTS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; GDI_CTX_SLOTS];

/// Is `h` a live GDI context. Lock-free, any IRQL.
pub(crate) fn is_gdi_context(h: usize) -> bool {
    h != 0 && GDI_CTX.iter().any(|s| s.load(Ordering::Acquire) == h)
}

/// DestroyContext: forget `h`. Atomics only.
pub(crate) fn forget_context(h: usize) {
    for s in GDI_CTX.iter() {
        let _ = s.compare_exchange(h, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

/// SubmitCommand census (any IRQL; atomics).
pub(crate) fn note_submit(private_size: u32, umd: u32, decoded: bool, claimed: bool) {
    SUB_N.fetch_add(1, Ordering::Relaxed);
    PRV_SZ.store((PRV_SZ.load(Ordering::Relaxed) & 0xffff) | (private_size.min(0xffff) << 16), Ordering::Relaxed);
    PRV_UMD.store(umd, Ordering::Relaxed);
    if decoded {
        PRV_OK.fetch_add(1, Ordering::Relaxed);
    }
    if claimed {
        CTX_CLAIM.fetch_add(1, Ordering::Relaxed);
    }
}
static ROP_MASK: AtomicU32 = AtomicU32::new(0);
pub(crate) static DROP: AtomicU32 = AtomicU32::new(0);
pub(crate) static WHY: AtomicU32 = AtomicU32::new(0);
pub(crate) static MASK: AtomicU32 = AtomicU32::new(0);

/// `GdiAccel` is 1 for this start. One relaxed load.
#[inline]
pub(crate) fn on() -> bool {
    ON.load(Ordering::Relaxed) != 0
}

/// The caps word for a knob snapshot (`query_adapter_info`), pure.
pub(crate) fn reported_caps(knobs: &crate::adapter::AdapterKnobs) -> u32 {
    caps_of(knobs).reported
}

fn caps_of(k: &crate::adapter::AdapterKnobs) -> ga::Caps {
    // `NvGdi`: the copies run on the paging copy channel, whatever the knobs of the other path say.
    if crate::ddi::nv_gdi::on() {
        return ga::resolve_caps(1);
    }
    ga::resolve_caps_with(
        k.gdi_accel,
        helios_kmd_logic::rm_vidmem::knob_on(k.gdi_redir_vram),
        k.gdi_rm_copy_engine == 1,
    )
}

/// StartDevice (PASSIVE), from `AdapterKnobs::read_at_start`: latch the knob, zero the counters,
/// and with the knob on write the mirrors. With the knob off nothing is written.
pub(crate) fn note_start(knobs: &crate::adapter::AdapterKnobs) {
    let knob = knobs.gdi_accel;
    let caps = caps_of(knobs);
    for c in [
        &CMD_N, &OP_N, &BAD, &BAD_WHY, &TAIL_CUT, &OP_MASK, &ROP_MASK, &DROP, &WHY, &MASK, &RK_IN, &RG_IN, &SUB_N,
        &PRV_OK, &CTX_CLAIM, &PRV_SZ, &PRV_UMD, &UNR_N, &UNR_K, &UNR_WH, &FGN_N, &FGN_DROP, &FGN_OP,
    ] {
        c.store(0, Ordering::Relaxed);
    }
    for s in SEG.iter().chain(SEG_PA.iter()) {
        s.store(0, Ordering::Relaxed);
    }
    CAPS.store(caps.reported, Ordering::Relaxed);
    ON.store(u32::from(caps.on), Ordering::Relaxed);
    crate::ddi::gdi_exec::reset_for_start(caps.on);
    if caps.on {
        publish_counters();
    } else if caps.reported != 0 || knob == 1 {
        // A one-bit experiment (knob 2 or 3): only the word is mirrored. Knob 1 without
        // `RedirVram`/`RmCopyEngine`: `GdiCaps` 0 says GDI acceleration was not reported.
        crate::diag::record_named_bytes(b"GdiKnob", knob);
        crate::diag::record_named_bytes(b"GdiCaps", caps.reported);
    }
}

/// Mirror the counters (PASSIVE only). With the knob off: nothing.
pub(crate) fn publish_counters() {
    if !on() {
        return;
    }
    let w = crate::diag::record_named_bytes;
    w(b"GdiKnob", 1);
    w(b"GdiCaps", CAPS.load(Ordering::Relaxed));
    w(b"GdiCmdN", CMD_N.load(Ordering::Relaxed));
    w(b"GdiOpN", OP_N.load(Ordering::Relaxed));
    w(b"GdiBad", BAD.load(Ordering::Relaxed));
    w(b"GdiBadWhy", BAD_WHY.load(Ordering::Relaxed));
    w(b"GdiTailCut", TAIL_CUT.load(Ordering::Relaxed));
    const SEG_NAMES: [&[u8]; 8] = [b"GdiSeg0", b"GdiSeg1", b"GdiSeg2", b"GdiSeg3", b"GdiSeg4", b"GdiSeg5", b"GdiSeg6", b"GdiSeg7"];
    const PA_NAMES: [&[u8]; 8] = [b"GdiSegPa0", b"GdiSegPa1", b"GdiSegPa2", b"GdiSegPa3", b"GdiSegPa4", b"GdiSegPa5", b"GdiSegPa6", b"GdiSegPa7"];
    for i in 0..8 {
        w(SEG_NAMES[i], SEG[i].load(Ordering::Relaxed));
        w(PA_NAMES[i], SEG_PA[i].load(Ordering::Relaxed));
    }
    w(b"GdiOpMask", OP_MASK.load(Ordering::Relaxed));
    w(b"GdiRopMask", ROP_MASK.load(Ordering::Relaxed));
    w(b"GdiDrop", DROP.load(Ordering::Relaxed));
    w(b"GdiWhy", WHY.load(Ordering::Relaxed));
    w(b"GdiMask", MASK.load(Ordering::Relaxed));
    w(b"GdiRkIn", RK_IN.load(Ordering::Relaxed));
    w(b"GdiRgIn", RG_IN.load(Ordering::Relaxed));
    w(b"GdiDevN", DEV_N.load(Ordering::Relaxed));
    w(b"GdiCtxN", CTX_N.load(Ordering::Relaxed));
    w(b"GdiCtxFl", CTX_FLAGS.load(Ordering::Relaxed));
    w(b"GdiSubN", SUB_N.load(Ordering::Relaxed));
    w(b"GdiPrvOk", PRV_OK.load(Ordering::Relaxed));
    w(b"GdiCtxClm", CTX_CLAIM.load(Ordering::Relaxed));
    w(b"GdiPrvSz", PRV_SZ.load(Ordering::Relaxed));
    w(b"GdiPrvUmd", PRV_UMD.load(Ordering::Relaxed));
    w(b"GdiUnrN", UNR_N.load(Ordering::Relaxed));
    w(b"GdiUnrK", UNR_K.load(Ordering::Relaxed));
    w(b"GdiUnrWH", UNR_WH.load(Ordering::Relaxed));
    w(b"GdiFgnN", FGN_N.load(Ordering::Relaxed));
    w(b"GdiFgnDrop", FGN_DROP.load(Ordering::Relaxed));
    w(b"GdiFgnOp", FGN_OP.load(Ordering::Relaxed));
    crate::ddi::gdi_exec::publish_counters();
}

/// `DxgkDdiCreateDevice` (PASSIVE): `flags` is `DXGK_CREATEDEVICEFLAGS.Value`. Bit 1 `GdiDevice`.
/// Counted with the knob off too (an atomic add), mirrored only with it on.
pub(crate) fn note_create_device(flags: u32) {
    if flags & 2 != 0 {
        DEV_N.fetch_add(1, Ordering::Relaxed);
        if on() {
            crate::diag::record_named_bytes(b"GdiDevN", DEV_N.load(Ordering::Relaxed));
        }
    }
}

/// `DxgkDdiCreateContext` (PASSIVE): `flags` is `DXGK_CREATECONTEXTFLAGS.Value`. Bit 1
/// `GdiContext` (bit 2 `VirtualAddressing`: such a context gets `DxgkDdiRenderGdi`, not RenderKm).
pub(crate) fn note_create_context(flags: u32, h: usize) {
    if flags & 2 != 0 {
        CTX_N.fetch_add(1, Ordering::Relaxed);
        CTX_FLAGS.store(flags, Ordering::Relaxed);
        for s in GDI_CTX.iter() {
            if s.compare_exchange(0, h, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                break;
            }
        }
        if on() {
            crate::diag::record_named_bytes(b"GdiCtxN", CTX_N.load(Ordering::Relaxed));
            crate::diag::record_named_bytes(b"GdiCtxFl", flags);
        }
    }
}

/// Record a reason a command is off the copy engine.
pub(crate) fn note_why(why: ga::Why) {
    WHY.store(why.code(), Ordering::Relaxed);
    MASK.fetch_or(why.bit(), Ordering::Relaxed);
}

/// Bytes of the DMA buffer one RenderKm writes: the private record's encoding, as a marker a
/// debugger can recognise (the KMD never reads it back: SubmitCommand reads the private data).
const DMA_MARKER_BYTES: usize = ga::PRIVATE_BYTES;

/// The most distinct allocation indices one buffer may reference that the patch list tracks; a
/// GDI context's lists are `DXGK_ALLOCATION_LIST_SIZE_GDICONTEXT` long.
const MAX_REFS: usize = 256;

/// Resolve one allocation-list index to a [`Surface`].
///
/// # Safety
/// `list` is dxgkrnl's allocation list of `len` entries for this RenderKm call.
unsafe fn surface_at(
    adapter: &AdapterContext,
    list: *const DXGK_ALLOCATIONLIST,
    len: u32,
    index: u32,
) -> Option<Surface> {
    if list.is_null() || index >= len {
        return None;
    }
    // SAFETY: `index < len` entries of dxgkrnl's list.
    let entry = unsafe { &*list.add(index as usize) };
    let h = entry.hDeviceSpecificAllocation;
    if h.is_null() {
        return None;
    }
    // The list entry's placement as dxgkrnl filled it: `SegmentId` (bits 1..5 of the dword at 8) and
    // `PhysicalAddress`/`VirtualAddress` (the qword at 16), read raw (the x64 layout, 24 bytes).
    let placement = if core::mem::size_of::<DXGK_ALLOCATIONLIST>() == 24 {
        let base = entry as *const DXGK_ALLOCATIONLIST as *const u8;
        // SAFETY: inside the 24-byte entry just bounds-checked.
        unsafe { Some(((core::ptr::read_unaligned(base.add(8) as *const u32) >> 1) & 0x1f, core::ptr::read_unaligned(base.add(16) as *const u64))) }
    } else {
        None
    };
    // `NvGdi`: a native surface has no `PresentAllocInfo`.
    if crate::ddi::nv_gdi::on() {
        // SAFETY: as below.
        let id = unsafe { crate::ddi::create_allocation::present_native_id(adapter, h) };
        if id != 0 {
            let surface = crate::ddi::nv_gdi::surface(id);
            if let (Some(s), Some((seg, addr))) = (&surface, placement) {
                note_placement(s.resource_id, seg, addr);
            }
            return surface;
        }
    }
    // SAFETY: a handle dxgkrnl round-trips from our OpenAllocation, as for a Present.
    let info = unsafe { crate::ddi::create_allocation::present_alloc_info(Some(adapter), h) }?;
    if let Some((seg, addr)) = placement {
        note_placement(info.resource_id, seg, addr);
    }
    let class = if crate::ddi::gdi_ce_glue::is_vram(info.resource_id) {
        SurfaceClass::Vram
    } else if info.storage == crate::ddi::create_allocation::PresentAllocationStorage::PitchedStandardBuffer {
        // A KMD standard buffer (staging, shadow, lookup table): its authoritative CPU view is
        // reachable whether VidMm holds it in system pages or in the Venus window.
        SurfaceClass::System
    } else if info.foreign.is_some() && info.foreign_identity {
        // A UMD-created NVK image with an RM identity: a copy-engine source (`ce_vram::foreign_source`).
        FGN_N.fetch_add(1, Ordering::Relaxed);
        SurfaceClass::Foreign
    } else {
        // Census of what is unreachable: storage << 24 | kind << 16 | foreign layout << 8 |
        // foreign identity << 9 | direct scanout << 10 (`GdiUnrK`), its extent (`GdiUnrWH`).
        UNR_N.fetch_add(1, Ordering::Relaxed);
        UNR_K.store(
            ((info.storage as u32) << 24)
                | ((info.kind & 0xff) << 16)
                | (u32::from(info.foreign.is_some()) << 8)
                | (u32::from(info.foreign_identity) << 9)
                | (u32::from(info.direct_scanout) << 10),
            Ordering::Relaxed,
        );
        UNR_WH.store((info.width.min(0xffff) << 16) | info.height.min(0xffff), Ordering::Relaxed);
        SurfaceClass::Unreachable
    };
    // Census: the standard/GDI type and whether the buffer is RM system memory.
    // SAFETY: the same live open handle `present_alloc_info` just resolved.
    let kind_bits = unsafe { crate::ddi::create_allocation::present_alloc_diag(h) }
        .map_or(0, |d| ((d.standard_allocation_type & 0xf) << 4) | (d.standard_gdi_surface_type & 0xf))
        | u32::from(class == SurfaceClass::System && crate::ddi::gdi_ce_glue::is_rm_standard(info.resource_id)) << 8;
    Some(Surface {
        resource_id: info.resource_id,
        width: info.width,
        height: info.height,
        pitch: info.pitch,
        class,
        format: info.format,
        kind_bits,
    })
}

/// Placement census of the allocations GDI buffers name (first 8 resources): resource id << 16 |
/// SegmentId << 8 | times seen (max 255), and the address dxgkrnl put in the list (>> 12, low 32
/// bits; GPU VA under GpuMmu, segment address otherwise).
static SEG: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];
static SEG_PA: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn note_placement(resource_id: u32, seg: u32, addr: u64) {
    let id = resource_id & 0xffff;
    if id == 0 {
        return;
    }
    for (i, s) in SEG.iter().enumerate() {
        let v = s.load(Ordering::Relaxed);
        if v == 0 {
            if s.compare_exchange(0, id << 16 | (seg & 0x1f) << 8 | 1, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                SEG_PA[i].store((addr >> 12) as u32, Ordering::Relaxed);
                return;
            }
            continue;
        }
        if v >> 16 == id {
            let n = (v & 0xff).saturating_add(1).min(0xff);
            s.store(id << 16 | (seg & 0x1f) << 8 | n, Ordering::Relaxed);
            SEG_PA[i].store((addr >> 12) as u32, Ordering::Relaxed);
            return;
        }
    }
}

fn note_opcode(cmd: &Cmd) {
    OP_MASK.fetch_or(1 << cmd.opcode(), Ordering::Relaxed);
    match *cmd {
        Cmd::BitBlt { rop, .. } => {
            ROP_MASK.fetch_or(1 << (rop as u32 & 7), Ordering::Relaxed);
        }
        Cmd::ColorFill { rop, .. } => {
            ROP_MASK.fetch_or(1 << (8 + (rop as u32 & 7)), Ordering::Relaxed);
        }
        _ => {}
    }
}

/// The fields `DxgkDdiRenderKm` (`DXGKARG_RENDER`) and `DxgkDdiRenderGdi` (`DXGKARG_RENDERGDI`)
/// share; the second has no patch lists (GPU virtual addressing: nothing to patch).
struct Call<'a> {
    p_command: *const c_void,
    command_length: u32,
    p_dma_buffer: &'a mut *mut c_void,
    /// The DMA buffer's GPU VA (RenderGdi), 0 for RenderKm: the job's identity for a
    /// record-less SubmitCommandVirtual (`gdi_exec::admit_unclaimed`).
    dma_va: u64,
    dma_size: u32,
    p_private: *mut c_void,
    private_size: u32,
    p_allocation_list: *const DXGK_ALLOCATIONLIST,
    allocation_list_size: u32,
    /// The output patch list's cursor and room (RenderKm only).
    patch_out: Option<(&'a mut *mut D3DDDI_PATCHLOCATIONLIST, u32)>,
    multipass: &'a mut u32,
}

/// `DxgkDdiRenderKm` with `GdiAccel` = 1 (PASSIVE).
///
/// # Safety
/// `h_context` and `args` are dxgkrnl's for this call; the command buffer, the DMA buffer, the
/// private data and the lists are valid for the sizes it states.
pub(crate) unsafe fn render_km(h_context: HANDLE, args: &mut DXGKARG_RENDER) -> NTSTATUS {
    RK_IN.fetch_add(1, Ordering::Relaxed);
    let room = if args.pPatchLocationListOut.is_null() { 0 } else { args.PatchLocationListOutSize };
    let call = Call {
        p_command: args.pCommand,
        command_length: args.CommandLength,
        p_dma_buffer: &mut args.pDmaBuffer,
        dma_va: 0,
        dma_size: args.DmaSize,
        p_private: args.pDmaBufferPrivateData,
        private_size: args.DmaBufferPrivateDataSize,
        p_allocation_list: args.pAllocationList as *const DXGK_ALLOCATIONLIST,
        allocation_list_size: args.AllocationListSize,
        patch_out: Some((&mut args.pPatchLocationListOut, room)),
        multipass: &mut args.MultipassOffset,
    };
    // SAFETY: as the caller's.
    unsafe { translate(h_context, call) }
}

/// `DxgkDdiRenderGdi` with `GdiAccel` = 1 (PASSIVE): the GDI command buffer on a GPU-virtual-
/// addressing adapter. dxgkrnl's `ADAPTER_RENDER::DdiRenderGdi` calls this DDI, not RenderKm,
/// when the adapter reports GpuMmu (this one does): same `DXGK_RENDERKM_COMMAND` stream, no patch
/// lists, the DMA buffer's GPU VA in place of the segment list (WDK `DXGKARG_RENDERGDI`).
///
/// # Safety
/// As [`render_km`].
pub(crate) unsafe fn render_gdi(h_context: HANDLE, args: &mut DXGKARG_RENDERGDI) -> NTSTATUS {
    RG_IN.fetch_add(1, Ordering::Relaxed);
    let call = Call {
        p_command: args.pCommand,
        command_length: args.CommandLength,
        p_dma_buffer: &mut args.pDmaBuffer,
        dma_va: args.DmaBufferGpuVirtualAddress,
        dma_size: args.DmaSize,
        p_private: args.pDmaBufferPrivateData,
        private_size: args.DmaBufferPrivateDataSize,
        p_allocation_list: args.pAllocationList as *const DXGK_ALLOCATIONLIST,
        allocation_list_size: args.AllocationListSize,
        patch_out: None,
        multipass: &mut args.MultipassOffset,
    };
    // SAFETY: as the caller's.
    unsafe { translate(h_context, call) }
}

/// The translation both entry points share.
///
/// # Safety
/// As [`render_km`].
unsafe fn translate(h_context: HANDLE, args: Call<'_>) -> NTSTATUS {
    let n = CMD_N.fetch_add(1, Ordering::Relaxed) + 1;
    if (args.dma_size as usize) < DMA_MARKER_BYTES {
        return crate::ddi::present_packet::STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER;
    }
    // SAFETY: a live hContext from our CreateContext.
    let adapter = unsafe { crate::device::ContextHandleRef::from_raw(h_context) }
        .and_then(|c| c.adapter());
    // The executor's own thread, started by the first GDI buffer (PASSIVE here).
    if let Some(a) = adapter {
        // SAFETY: PASSIVE (RenderKm / RenderGdi); `stop_hpd` joins the thread before the adapter goes.
        unsafe { crate::ddi::gdi_thread::ensure_started(a) };
    }

    // Distinct allocation indices referenced, for the patch list.
    let mut refs = [0u32; MAX_REFS];
    let mut nrefs = 0usize;
    fn add_ref(i: u32, refs: &mut [u32; MAX_REFS], nrefs: &mut usize) {
        if refs[..*nrefs].contains(&i) || *nrefs >= MAX_REFS {
            return;
        }
        refs[*nrefs] = i;
        *nrefs += 1;
    }

    let mut ops: Vec<gx::Op> = Vec::new();
    let len = args.command_length as usize;
    if len > 0 && !args.p_command.is_null() {
        // SAFETY: dxgkrnl's command buffer, `CommandLength` readable bytes (kernel memory, no
        // try/except needed per the DDI's remarks).
        let bytes = unsafe { core::slice::from_raw_parts(args.p_command as *const u8, len) };
        let mut parser = ga::Parser::new(bytes, args.p_command as u64);
        let list = args.p_allocation_list;
        let list_len = args.allocation_list_size;
        while let Some(next) = parser.next_cmd() {
            let cmd = match next {
                Ok(cmd) => cmd,
                Err(bad) => {
                    BAD.fetch_add(1, Ordering::Relaxed);
                    BAD_WHY.store(bad.code(), Ordering::Relaxed);
                    break;
                }
            };
            OP_N.fetch_add(1, Ordering::Relaxed);
            note_opcode(&cmd);
            let (dst_i, src_i) = cmd.indices();
            for i in [dst_i, src_i[0], src_i[1]].into_iter().flatten() {
                if i < list_len {
                    add_ref(i, &mut refs, &mut nrefs);
                }
            }
            let resolve = |i: Option<u32>| -> Option<Surface> {
                let a = adapter?;
                // SAFETY: dxgkrnl's list of `list_len` entries.
                i.and_then(|i| unsafe { surface_at(a, list, list_len, i) })
            };
            let dst = resolve(dst_i);
            let srcs = [resolve(src_i[0]), resolve(src_i[1])];
            let (engine, why) = ga::plan(&cmd, dst.as_ref(), [srcs[0].as_ref(), srcs[1].as_ref()]);
            if let Some(w) = why {
                note_why(w);
            }
            // A foreign NVK image used other than as a SRCCOPY source: dropped by the plan.
            let fgn_dst = dst.is_some_and(|d| d.class == SurfaceClass::Foreign);
            let fgn_src = srcs.iter().flatten().any(|s| s.class == SurfaceClass::Foreign);
            if engine == ga::Engine::Drop && (fgn_dst || fgn_src) {
                FGN_DROP.fetch_add(1, Ordering::Relaxed);
                let rop = match cmd {
                    Cmd::BitBlt { rop, .. } | Cmd::ColorFill { rop, .. } => rop as u32,
                    _ => 0,
                };
                FGN_OP.store(cmd.opcode() | u32::from(fgn_dst) << 8 | u32::from(fgn_src) << 9 | rop << 16, Ordering::Relaxed);
            }
            gx::note_census(&cmd, dst.as_ref(), [srcs[0].as_ref(), srcs[1].as_ref()]);
            if let Some(d) = dst.as_ref() {
                gx::note_dst_seen(d);
            }
            if matches!(cmd, Cmd::Escape) {
                continue;
            }
            // The destination sub-rectangles, materialised and clipped.
            let mut subs: Vec<Rect> = Vec::new();
            let dst_rect = cmd.dst_rect();
            let count = cmd.subs().count() as usize;
            if subs.try_reserve_exact(count.max(1)).is_err() {
                DROP.fetch_add(1, Ordering::Relaxed);
                note_why(ga::Why::CpuFailed);
                continue;
            }
            match cmd.subs() {
                ga::SubRects::None => subs.push(gx::clip_sub(&dst_rect, &dst_rect, dst.as_ref())),
                ga::SubRects::Inline { offset, count } => {
                    for i in 0..count {
                        if let Some(r) = ga::inline_rect(bytes, offset, i) {
                            subs.push(gx::clip_sub(&r, &dst_rect, dst.as_ref()));
                        }
                    }
                }
                ga::SubRects::External { ptr, count } => {
                    // SAFETY: dxgkrnl's kernel array of `count` RECTs (bounded by the parser's
                    // MAX_SUB_RECTS); kernel buffers need no try/except (DDI remarks).
                    let raw = unsafe {
                        core::slice::from_raw_parts(ptr as *const u8, count as usize * ga::layout::RECT_BYTES)
                    };
                    for i in 0..count {
                        if let Some(r) = ga::rect_at(raw, i) {
                            subs.push(gx::clip_sub(&r, &dst_rect, dst.as_ref()));
                        }
                    }
                }
            }
            subs.retain(|r| !r.is_empty());
            if ops.try_reserve(1).is_err() {
                DROP.fetch_add(1, Ordering::Relaxed);
                note_why(ga::Why::CpuFailed);
                continue;
            }
            ops.push(gx::Op { cmd, dst, srcs, engine, why, subs });
        }
        TAIL_CUT.fetch_add(parser.tail_cut(), Ordering::Relaxed);
    }

    // The output patch list: one reference per allocation the buffer uses (dxgkrnl's contract:
    // "insert all the references to allocations into the output patch-location list"). The
    // decorative GpuMmu has nothing to patch (`DxgkDdiPatch` is a no-op), the entries only keep
    // the list honest.
    // RenderGdi (GPU virtual addressing) has no patch list.
    let Call { p_dma_buffer, dma_va, p_private, private_size, patch_out, multipass, .. } = args;
    if let Some((cursor, room)) = patch_out {
        if nrefs > room as usize || (nrefs > 0 && cursor.is_null()) {
            // Nothing committed yet: dxgkrnl retries with fresh lists and the commands are parsed
            // again.
            return crate::ddi::present_packet::STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER;
        }
        for (k, &index) in refs[..nrefs].iter().enumerate() {
            // SAFETY: `k < nrefs <= PatchLocationListOutSize` entries of dxgkrnl's output list.
            unsafe {
                let patch = cursor.add(k);
                core::ptr::write_bytes(patch, 0, 1);
                (*patch).AllocationIndex = index;
            }
        }
        if nrefs > 0 {
            // SAFETY: advancing within the list by the entries written.
            *cursor = unsafe { cursor.add(nrefs) };
        }
    }

    // The private data: a RenderKm buffer carries no Present, flip or execution record. dxgkrnl
    // recycles DMA buffers, so the whole private range is cleared first (a stale `HPBL` prefix
    // would gate this buffer's fence on an old copy), then the job record is written. Job 0 (no
    // command to run, or the table refused it) makes SubmitCommand gate nothing.
    // GdiOff 0x80: run the commands here, on win32k's thread, before the buffer is submitted.
    if !ops.is_empty() && gx::sync_mode() {
        if let Some(a) = adapter {
            // SAFETY: RenderKm / RenderGdi run at PASSIVE_LEVEL.
            let passive = unsafe { crate::irql::PassiveLevel::assume() };
            gx::run_now(passive, a, &ops);
            ops.clear();
        }
    }
    let job = if ops.is_empty() {
        0
    } else {
        let n_ops = ops.len() as u32;
        let id = gx::commit(ops, h_context as usize, dma_va);
        if id == 0 {
            DROP.fetch_add(n_ops, Ordering::Relaxed);
            note_why(ga::Why::CpuFailed);
        }
        id
    };
    // A refill of this DMA buffer: the context's unsubmitted jobs of its earlier fills are dead
    // (also when this render committed no job).
    gx::note_render(h_context as usize, dma_va, job);
    let rec = ga::Private { job }.encode();
    PRV_SZ.store((PRV_SZ.load(Ordering::Relaxed) & !0xffff) | private_size.min(0xffff), Ordering::Relaxed);
    if !p_private.is_null() {
        let size = private_size as usize;
        // SAFETY: dxgkrnl's private data of `size` writable bytes.
        unsafe {
            core::ptr::write_bytes(p_private as *mut u8, 0, size);
            if size >= rec.len() {
                core::ptr::copy_nonoverlapping(rec.as_ptr(), p_private as *mut u8, rec.len());
            }
        }
    }
    // SAFETY: `DmaSize >= DMA_MARKER_BYTES` writable bytes at `pDmaBuffer`.
    unsafe {
        core::ptr::copy_nonoverlapping(rec.as_ptr(), *p_dma_buffer as *mut u8, DMA_MARKER_BYTES);
        *p_dma_buffer = (*p_dma_buffer as *mut u8).add(DMA_MARKER_BYTES) as *mut c_void;
    }
    *multipass = 0;

    if n == 1 || n % 64 == 0 {
        publish_counters();
    }
    STATUS_SUCCESS
}
