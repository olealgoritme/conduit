//! Blt Presents on NVIDIA (native) contexts: what the two sides are, and the copy between two
//! native surfaces or into a window surface of Windows' own (`NvBltCopy`, default 1). The rules are `helios_kmd_logic::native_blt`'s.
//!
//! The way of a copy:
//!
//! 1. `DxgkDdiPresent` ([`note_present`], PASSIVE) reads the 32-byte allocation array, decides,
//!    and leaves the copy under its context.
//! 2. `DxgkDdiSignalMonitoredFence` ([`file`]) ties it to the queue and the fence value of the
//!    submission that follows.
//! 3. `DxgkDdiSubmitCommandToHwQueue` ([`take`], `hws::submit_present`, DISPATCH) queues it
//!    behind the queue's earlier work and holds the channel's GP_PUT where it is.
//! 4. When that work is done, `hws::settle` hands it to this module's thread ([`start`]), which
//!    runs it on the paging copy channel (`native_memory::gpu_copy`, waits for it) and reports
//!    `hws::finish_present_copy`: the held submissions go out, the Present's fence is written.
//!
//! A copy that cannot run (no thread, no channel, an allocation gone) ends the same way without
//! copying (`NvBltFail`): the destination keeps its bytes and nothing waits for it.
//!
//! The thread has the lifecycle of `ddi/gdi_thread.rs`: started by the first copy, stopped and
//! joined in `AdapterContext::stop_hpd`.
//!
//! Counters (`publish_counters`, NVIDIA personality): Blt Presents by class: `NvBltNoHandle` (a
//! side is missing), `NvBltNN` (both native), `NvBltNH` (native source, destination of the KMD's
//! own kind: dxgkrnl's standard allocations), `NvBltHN`, `NvBltHH`; of both-native ones
//! `NvBltOk` could be copied, `NvBltWhyN` not, `NvBltWhy` the last `native_blt::Why`. With the
//! knob on: `NvBltStash` left for a submission, `NvBltLost` no room or no thread, `NvBltDone`
//! copied, `NvBltFail` / `NvBltFailWhy` given up (`native_memory::fall`), `NvBltUs` /
//! `NvBltMaxUs` the time of the copies (map, copy, unmap). Into window surfaces: `NvBltWin` could
//! be copied, `NvBltWinWhyN` not, `NvBltWinWhy` the last reason; `NvBltWinFl` the last present
//! flags, `NvBltWinFmt` the source record's format << 16 | the destination's DXGI format,
//! `NvBltWinDst` the destination's width << 16 | height; `NvBltWinMap` copies that had to map
//! their surfaces, `NvBltWinGpu` the microseconds waited for the copies themselves.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use alloc::vec::Vec;

use helios_kmd_logic::native_blt::{self as logic, Blit, Class, Rect, Request, Table};
use wdk_sys::ntddk::{KeInitializeEvent, KeSetEvent, KeWaitForSingleObject, PsTerminateSystemThread};
use wdk_sys::{KEVENT, PVOID};

use crate::adapter::AdapterContext;
use crate::device::ContextHandleRef;
use crate::dxgk::*;
use crate::irql::PassiveLevel;
use crate::sync::SpinLock;

static CLASSES: [AtomicU32; logic::CLASSES] = [const { AtomicU32::new(0) }; logic::CLASSES];
static WHY: AtomicU32 = AtomicU32::new(0);
static WHY_N: AtomicU32 = AtomicU32::new(0);
static OK: AtomicU32 = AtomicU32::new(0);
static STASHED: AtomicU32 = AtomicU32::new(0);
static LOST: AtomicU32 = AtomicU32::new(0);
static DONE: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);
static FAIL_WHY: AtomicU32 = AtomicU32::new(0);
static US: AtomicU32 = AtomicU32::new(0);
static MAX_US: AtomicU32 = AtomicU32::new(0);

static WIN: AtomicU32 = AtomicU32::new(0);
static WIN_WHY: AtomicU32 = AtomicU32::new(0);
static WIN_WHY_N: AtomicU32 = AtomicU32::new(0);
static WIN_FLAGS: AtomicU32 = AtomicU32::new(0);
static WIN_FORMATS: AtomicU32 = AtomicU32::new(0);
static WIN_SIZE: AtomicU32 = AtomicU32::new(0);

/// `NvBltFailWhy` of a window copy whose surface has a page not in the aperture now.
const WHY_NO_PAGES: u32 = 0xfe;
/// `NvBltFailWhy` of a copy given up because the thread is stopping or gone.
const WHY_NO_THREAD: u32 = 0xff;

/// The copies on their way. Taken alone or under `hws`'s registry lock, never around it.
static TABLE: SpinLock<Table<32>> = SpinLock::new(Table::new());

/// `NvBltCopy`, read once (PASSIVE).
fn copy_on() -> bool {
    static KNOB: AtomicU32 = AtomicU32::new(u32::MAX);
    let mut value = KNOB.load(Ordering::Relaxed);
    if value == u32::MAX {
        value = crate::diag::read_config_dword(
            crate::diag::KnobName::new(b"NvBltCopy"),
            logic::DEFAULT_KNOB,
        )
        .min(u32::MAX - 1);
        KNOB.store(value, Ordering::Relaxed);
    }
    value & 1 != 0
}

/// Sub-rectangles looked at (one of them must be the whole surface).
const SUB_RECTS: usize = 16;

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

/// A Blt Present of `context`: classify it, and leave its copy for the submission. Nothing for
/// a context without NVDA data or without virtual addressing. PASSIVE (DxgkDdiPresent).
///
/// # Safety
/// `args` is dxgkrnl's live argument struct of a Present with the Blt flag.
pub(crate) unsafe fn note_present(
    adapter: &AdapterContext,
    context: &ContextHandleRef<'_>,
    args: &DXGKARG_PRESENT,
) {
    if !context.nvda() || context.create_flags() & logic::CONTEXT_VIRTUAL_ADDRESSING == 0 {
        return;
    }
    let copying = copy_on();
    if copying {
        TABLE.lock().clear_stash(context.token());
    }
    // SAFETY: a POD pointer read; for this kind of context the arm is `pAllocationInfo`.
    let list = unsafe { args.__bindgen_anon_1.pAllocationList } as *const [u8; logic::INFOS_BYTES];
    if list.is_null() {
        return;
    }
    // SAFETY: dxgkrnl's array of DXGK_PRESENT_MAX_INDEX + 1 entries of 32 bytes, live for the
    // call (`logic` module doc).
    let infos = unsafe { core::ptr::read_unaligned(list) };
    let handles = logic::info_handles(&infos);
    // SAFETY: null, or a device-specific handle this driver returned from OpenAllocation; the
    // lookup checks its magic.
    let native = |h: u64| unsafe {
        crate::ddi::create_allocation::present_native_id(adapter, h as usize as HANDLE)
    };
    let ids = (native(handles.0), native(handles.1));
    let class = logic::classify(handles, ids);
    CLASSES[class as usize].fetch_add(1, Ordering::Relaxed);
    if class != Class::BothNative && class != Class::ToHelios {
        return;
    }
    let mut subs = [Rect::default(); SUB_RECTS];
    let listed = if args.pDstSubRects.is_null() {
        0
    } else {
        args.SubRectCnt as usize
    };
    let mut count = 0;
    for (i, sub) in subs.iter_mut().enumerate().take(listed) {
        // SAFETY: dxgkrnl's array of `SubRectCnt` RECTs, valid for this call; read unaligned
        // because the DDI does not promise alignment.
        let r = unsafe { core::ptr::read_unaligned(args.pDstSubRects.add(i)) };
        *sub = rect(r.left, r.top, r.right, r.bottom);
        count = i + 1;
    }
    let (from, to) = (&args.SrcRect, &args.DstRect);
    let request = Request {
        // SAFETY: the plain UINT arm of DXGK_PRESENTFLAGS.
        flags: unsafe { args.Flags.__bindgen_anon_1.Value },
        multipass: args.MultipassOffset,
        source: rect(from.left, from.top, from.right, from.bottom),
        destination: rect(to.left, to.top, to.right, to.bottom),
        sub_rects: &subs[..count],
    };
    let blit = if class == Class::ToHelios {
        // SAFETY: as `native` above.
        let info = unsafe {
            crate::ddi::create_allocation::present_alloc_info(
                Some(adapter),
                handles.1 as usize as HANDLE,
            )
        };
        match window_blit(&request, ids.0, info) {
            Ok(blit) => {
                WIN.fetch_add(1, Ordering::Relaxed);
                blit
            }
            Err(why) => {
                WIN_WHY.store(why as u32, Ordering::Relaxed);
                WIN_WHY_N.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    } else {
        match native_blit(&request, ids) {
            Ok(blit) => {
                OK.fetch_add(1, Ordering::Relaxed);
                blit
            }
            Err(why) => {
                WHY.store(why as u32, Ordering::Relaxed);
                WHY_N.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    };
    if !copying {
        return;
    }
    // SAFETY: PASSIVE_LEVEL (DxgkDdiPresent); `stop` joins the thread before the adapter goes.
    unsafe { ensure_started(adapter) };
    let stashed = running() && TABLE.lock().stash(context.token(), blit);
    let counter = if stashed { &STASHED } else { &LOST };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// The copy between two native surfaces.
fn native_blit(request: &Request<'_>, ids: (u32, u32)) -> Result<Blit, logic::Why> {
    let sides = (
        crate::virtio::native_memory::blt_side(ids.0),
        crate::virtio::native_memory::blt_side(ids.1),
    );
    // `NvGdi`: the window's surface is native too.
    if crate::ddi::nv_gdi::on() && crate::virtio::native_memory::is_gdi(ids.1) {
        let (Some(source), Some(destination)) = sides else {
            return Err(logic::Why::NoSurface);
        };
        let max = helios_kmd_logic::pg_gpu::HELD_SLOT_BYTES;
        let (bytes, window) = logic::tiled_copy(request, ids, &source, &destination, max)?;
        return Ok(Blit {
            source: ids.0,
            destination: ids.1,
            bytes,
            window: Some(window),
            tiled: true,
        });
    }
    let bytes = match sides {
        (Some(source), Some(destination)) => logic::whole_copy(
            request,
            ids,
            &source,
            &destination,
            helios_kmd_logic::pg_gpu::CHUNK_BYTES,
        ),
        _ => Err(logic::Why::NoSurface),
    }?;
    Ok(Blit {
        source: ids.0,
        destination: ids.1,
        bytes,
        window: None,
        tiled: false,
    })
}

/// The copy of native surface `source` into a window surface of Windows' own.
fn window_blit(
    request: &Request<'_>,
    source: u32,
    destination: Option<crate::ddi::create_allocation::PresentAllocInfo>,
) -> Result<Blit, logic::Why> {
    let to = destination.ok_or(logic::Why::Destination)?;
    let from = crate::virtio::native_memory::blt_side(source).ok_or(logic::Why::NoSurface)?;
    let dxgi_format = to.resolved_dxgi_format().unwrap_or(0);
    WIN_FLAGS.store(request.flags, Ordering::Relaxed);
    WIN_FORMATS.store(from.format << 16 | dxgi_format & 0xffff, Ordering::Relaxed);
    WIN_SIZE.store(to.width << 16 | to.height & 0xffff, Ordering::Relaxed);
    if to.plane_offset != 0 || !crate::ddi::aperture_pages::tracked(to.resource_id) {
        return Err(logic::Why::Destination);
    }
    let (bytes, window) = logic::window_copy(
        request,
        &from,
        &logic::Linear {
            width: to.width,
            height: to.height,
            pitch: to.pitch,
            dxgi_format,
        },
        helios_kmd_logic::pg_gpu::CHUNK_BYTES,
    )?;
    Ok(Blit {
        source,
        destination: to.resource_id,
        bytes,
        window: Some(window),
        tiled: false,
    })
}

/// The fence request of `context`'s Present: its submission will be `value` on `queue`.
pub(crate) fn file(context: usize, queue: usize, value: u64) {
    let _ = TABLE.lock().file(context, queue, value);
}

/// The copy of the submission `value` on `queue`. <= DISPATCH.
pub(crate) fn take(queue: usize, value: u64) -> Option<u32> {
    TABLE.lock().take(queue, value)
}

/// Copy `token` may run: hand it to the thread. `false`: it will not run. Atomics, a spinlock
/// and `KeSetEvent`: <= DISPATCH, legal under `hws`'s registry lock.
pub(crate) fn start(token: u32) -> bool {
    if !running() {
        give_up(token);
        return false;
    }
    if !TABLE.lock().ready(token) {
        return false;
    }
    kick();
    true
}

/// Copy `token` will not run.
pub(crate) fn give_up(token: u32) {
    TABLE.lock().done(token);
    FAIL_WHY.store(WHY_NO_THREAD, Ordering::Relaxed);
    FAILED.fetch_add(1, Ordering::Relaxed);
}

/// `queue` is being destroyed.
pub(crate) fn forget_queue(queue: usize) {
    TABLE.lock().forget_queue(queue);
}

/// One copy, to its end. `Err`: `native_memory::fall`, or [`WHY_NO_PAGES`].
fn run(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    copy: &Blit,
    pfns: &mut Vec<u64>,
) -> Result<(), u32> {
    use crate::virtio::native_memory::{gpu_copy, CopyTo};
    let to = match &copy.window {
        Some(window) if copy.tiled => return crate::ddi::nv_gdi::present(passive, adapter, copy, window),
        None => CopyTo::Native(copy.destination),
        Some(window) => {
            let count = window.bytes.div_ceil(4096) as usize;
            pfns.clear();
            // Reserved here: `pages` appends under a spinlock.
            pfns.try_reserve(count).map_err(|_| WHY_NO_PAGES)?;
            crate::ddi::aperture_pages::pages(copy.destination, count, pfns).ok_or(WHY_NO_PAGES)?;
            CopyTo::Pages { resource: copy.destination, pfns, window }
        }
    };
    gpu_copy(passive, adapter, copy.source, to, copy.bytes)
}

/// Run the copies that are ready. PASSIVE (this module's thread).
fn service(passive: PassiveLevel, adapter: &AdapterContext) {
    // The page list of a window copy, kept between copies.
    let mut pfns = Vec::new();
    loop {
        // A statement of its own: the lock is not held while the copy runs.
        let next = TABLE.lock().next_ready();
        let Some(job) = next else {
            return;
        };
        let began = crate::adapter::foreign_scanout::now_100ns();
        let result = if stopping() {
            Err(WHY_NO_THREAD)
        } else {
            run(passive, adapter, &job.copy, &mut pfns)
        };
        let took = crate::adapter::foreign_scanout::now_100ns().saturating_sub(began) / 10;
        let us = u32::try_from(took).unwrap_or(u32::MAX);
        match result {
            Ok(()) => {
                DONE.fetch_add(1, Ordering::Relaxed);
                US.fetch_add(us, Ordering::Relaxed);
                MAX_US.fetch_max(us, Ordering::Relaxed);
            }
            Err(why) => {
                FAIL_WHY.store(why, Ordering::Relaxed);
                FAILED.fetch_add(1, Ordering::Relaxed);
            }
        }
        TABLE.lock().done(job.token);
        crate::ddi::hws::finish_present_copy(adapter, job.queue, job.token);
    }
}

/// Mirror the counters (`hws::publish_counters`, NVIDIA personality). PASSIVE.
pub(crate) fn publish_counters() {
    let r = |c: &AtomicU32| c.load(Ordering::Relaxed);
    let rec = crate::diag::record_named_bytes;
    rec(b"NvBltCopyOn", u32::from(copy_on()));
    rec(b"NvBltNoHandle", r(&CLASSES[Class::NoHandle as usize]));
    rec(b"NvBltNN", r(&CLASSES[Class::BothNative as usize]));
    rec(b"NvBltNH", r(&CLASSES[Class::ToHelios as usize]));
    rec(b"NvBltHN", r(&CLASSES[Class::FromHelios as usize]));
    rec(b"NvBltHH", r(&CLASSES[Class::Neither as usize]));
    rec(b"NvBltWhy", r(&WHY));
    rec(b"NvBltWhyN", r(&WHY_N));
    rec(b"NvBltOk", r(&OK));
    rec(b"NvBltStash", r(&STASHED));
    rec(b"NvBltLost", r(&LOST));
    rec(b"NvBltDone", r(&DONE));
    rec(b"NvBltFail", r(&FAILED));
    rec(b"NvBltFailWhy", r(&FAIL_WHY));
    rec(b"NvBltUs", r(&US));
    rec(b"NvBltMaxUs", r(&MAX_US));
    rec(b"NvBltWin", r(&WIN));
    rec(b"NvBltWinWhy", r(&WIN_WHY));
    rec(b"NvBltWinWhyN", r(&WIN_WHY_N));
    rec(b"NvBltWinFl", r(&WIN_FLAGS));
    rec(b"NvBltWinFmt", r(&WIN_FORMATS));
    rec(b"NvBltWinDst", r(&WIN_SIZE));
    let (maps, gpu_us) = crate::virtio::native_memory::window_copy_counters();
    rec(b"NvBltWinMap", maps);
    rec(b"NvBltWinGpu", gpu_us);
}

// ── the thread ───────────────────────────────────────────────────────────────────────────────

struct Ev(UnsafeCell<KEVENT>);
// SAFETY: a KEVENT is a dispatcher object, shared by design; initialised before the thread exists
// and only touched through the Ke* calls.
unsafe impl Sync for Ev {}

/// Work or stop. SynchronizationEvent.
static REQ: Ev = Ev(UnsafeCell::new(unsafe { core::mem::zeroed() }));
/// Exited latch. NotificationEvent.
static EXITED: Ev = Ev(UnsafeCell::new(unsafe { core::mem::zeroed() }));

static THREAD: AtomicUsize = AtomicUsize::new(0);
static ADAPTER: AtomicUsize = AtomicUsize::new(0);
static STOPPING: AtomicU32 = AtomicU32::new(0);
static LEAKED: AtomicU32 = AtomicU32::new(0);
/// Serialises `ensure_started` callers (0 idle, 1 starting).
static STARTING: AtomicU32 = AtomicU32::new(0);

extern "C" {
    static PsThreadType: *mut wdk_sys::POBJECT_TYPE;
}

fn running() -> bool {
    THREAD.load(Ordering::Acquire) != 0 && !stopping()
}

fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire) != 0
}

/// The thread could not be joined: the adapter it reads must stay allocated.
pub(crate) fn leaked() -> bool {
    LEAKED.load(Ordering::Acquire) != 0
}

fn kick() {
    if THREAD.load(Ordering::Acquire) != 0 {
        // SAFETY: REQ was initialised before THREAD was published; <= DISPATCH, no wait.
        unsafe { KeSetEvent(REQ.0.get(), 0, 0) };
    }
}

/// Start the thread once. Idempotent; refuses after a leak or with the adapter stopping.
///
/// # Safety
/// PASSIVE_LEVEL. `adapter` outlives the thread: [`stop`] (from `stop_hpd`) joins it first.
unsafe fn ensure_started(adapter: &AdapterContext) {
    if THREAD.load(Ordering::Acquire) != 0 || leaked() || !adapter.hpd_running() {
        return;
    }
    if STARTING.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return;
    }
    if THREAD.load(Ordering::Acquire) == 0 {
        STOPPING.store(0, Ordering::Release);
        ADAPTER.store(adapter as *const AdapterContext as usize, Ordering::Release);
        // SAFETY: no thread uses the events now (none exists); PASSIVE.
        unsafe {
            KeInitializeEvent(REQ.0.get(), 1, 0);
            KeInitializeEvent(EXITED.0.get(), 0, 0);
        }
        let mut handle: wdk_sys::HANDLE = core::ptr::null_mut();
        const THREAD_ALL_ACCESS: u32 = 0x001F_FFFF;
        // SAFETY: PASSIVE_LEVEL; a kernel system thread with no context.
        let st = unsafe {
            wdk_sys::ntddk::PsCreateSystemThread(
                &mut handle,
                THREAD_ALL_ACCESS,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                Some(routine),
                core::ptr::null_mut(),
            )
        };
        if st == STATUS_SUCCESS && !handle.is_null() {
            THREAD.store(handle as usize, Ordering::Release);
        } else {
            ADAPTER.store(0, Ordering::Release);
        }
    }
    STARTING.store(0, Ordering::Release);
}

/// Stop and join (PASSIVE; blocks up to 5 s per wait). Idempotent.
pub(crate) fn stop() {
    let h = THREAD.swap(0, Ordering::AcqRel);
    if h == 0 {
        return;
    }
    STOPPING.store(1, Ordering::Release);
    // SAFETY: initialised event; PASSIVE.
    unsafe { KeSetEvent(REQ.0.get(), 0, 0) };
    const JOIN_TIMEOUT_100NS: i64 = -50_000_000;
    let mut timeout: wdk_sys::LARGE_INTEGER = unsafe { core::mem::zeroed() };
    timeout.QuadPart = JOIN_TIMEOUT_100NS;
    // SAFETY: the exited latch is a NotificationEvent set by the thread just before it ends.
    let exited = unsafe { KeWaitForSingleObject(EXITED.0.get() as PVOID, 0, 0, 0, &mut timeout) };
    let mut joined = exited == STATUS_SUCCESS;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let mut obj: PVOID = core::ptr::null_mut();
    // SAFETY: `h` is the live handle `ensure_started` created; PsThreadType validates it.
    let st = unsafe {
        wdk_sys::ntddk::ObReferenceObjectByHandle(
            h as wdk_sys::HANDLE,
            SYNCHRONIZE,
            *PsThreadType,
            0,
            &mut obj,
            core::ptr::null_mut(),
        )
    };
    if st == STATUS_SUCCESS && !obj.is_null() {
        let mut timeout: wdk_sys::LARGE_INTEGER = unsafe { core::mem::zeroed() };
        timeout.QuadPart = JOIN_TIMEOUT_100NS;
        // SAFETY: waiting on the ETHREAD at PASSIVE_LEVEL, then releasing our reference.
        let wait = unsafe { KeWaitForSingleObject(obj, 0, 0, 0, &mut timeout) };
        unsafe { wdk_sys::ntddk::ObfDereferenceObject(obj) };
        joined = wait == STATUS_SUCCESS;
    }
    if joined {
        ADAPTER.store(0, Ordering::Release);
    } else {
        LEAKED.store(1, Ordering::Release);
    }
    // SAFETY: closing the handle we created.
    let _ = unsafe { wdk_sys::ntddk::ZwClose(h as wdk_sys::HANDLE) };
}

unsafe extern "C" fn routine(_context: *mut c_void) {
    // SAFETY: a system thread runs at PASSIVE_LEVEL.
    let passive = unsafe { PassiveLevel::assume() };
    loop {
        // SAFETY: initialised event; a kick or a stop wakes it.
        let _ = unsafe { KeWaitForSingleObject(REQ.0.get() as PVOID, 0, 0, 0, core::ptr::null_mut()) };
        let a = ADAPTER.load(Ordering::Acquire);
        if a != 0 {
            // SAFETY: `stop` joins this thread before the adapter can be freed (or latches the
            // leak, which keeps it allocated). With a stop asked this only gives the rest up.
            service(passive, unsafe { &*(a as *const AdapterContext) });
        }
        if stopping() {
            break;
        }
    }
    // SAFETY: the latch `stop` waits on; then the thread ends.
    unsafe { KeSetEvent(EXITED.0.get(), 0, 0) };
    let _ = unsafe { PsTerminateSystemThread(STATUS_SUCCESS) };
}
