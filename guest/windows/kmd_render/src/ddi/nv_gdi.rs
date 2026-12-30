//! `NvGdi` (default 0): GDI acceleration with the NVIDIA personality. The I/O half of
//! `helios_kmd_logic::nv_gdi`.
//!
//! With the knob at 1:
//!
//! * `DXGK_DRIVERCAPS.PresentationCaps` is `gdi_accel::ACCEL_CAPS` (`gdi_accel::reported_caps`);
//! * a GDI `TEXTURE` or `STAGING` surface gets NVIDIA's record ([`describe`]) and is native video
//!   memory; `STAGING_CPUVISIBLE` and `LOOKUPTABLE` surfaces stay the KMD's, in the aperture, with
//!   their system pages tracked (`ddi/aperture_pages.rs`);
//! * the GDI executor (`ddi/gdi_exec.rs`) names a native surface by [`resource_of`] its id and runs
//!   its copies and fills here, on the paging copy channel ([`run_ce`]); the commands the copy
//!   engine cannot do take the executor's CPU path, whose windows of a native surface go through a
//!   bounce buffer ([`read`], [`write`]);
//! * a blt-model Present into such a surface is a copy inside video memory ([`present`]).
//!
//! `DxgkDdiPresentToHwQueue` stays unregistered: dxgkrnl uses `DxgkDdiPresent` without it, for the
//! GDI context too.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use helios_kmd_logic::ce_present::Remap;
use helios_kmd_logic::gdi_accel::{self as ga, Cmd, Rect, Surface, SurfaceClass};
use helios_kmd_logic::nv_gdi::{self as logic, Move};
use wdk_sys::ntddk::MmGetPhysicalAddress;

use crate::adapter::AdapterContext;
use crate::ddi::gdi_exec::Op;
use crate::irql::PassiveLevel;
use crate::sync::SpinLock;
use crate::virtio::native_memory::{self as mem, RectSide, RectWork};

/// Surfaces described as native: `TEXTURE`, `STAGING`.
static TEXTURES: AtomicU32 = AtomicU32::new(0);
static STAGINGS: AtomicU32 = AtomicU32::new(0);
/// `TEXTURE` / `STAGING` requests left to the KMD's own allocations, and the last one's
/// `D3DDDIFORMAT`.
static OTHERS: AtomicU32 = AtomicU32::new(0);
static OTHER_FORMAT: AtomicU32 = AtomicU32::new(0);
/// GDI copies and fills the copy engine did, and their rectangles.
static COPIES: AtomicU32 = AtomicU32::new(0);
static FILLS: AtomicU32 = AtomicU32::new(0);
static RECTS: AtomicU32 = AtomicU32::new(0);
/// Commands left to the CPU path because the copy engine cannot do them.
static CPU: AtomicU32 = AtomicU32::new(0);
/// Copy-engine work that failed, and the last reason (`native_memory::fall`, [`WHY_PAGES`] ..).
static CE_FAIL: AtomicU32 = AtomicU32::new(0);
static CE_WHY: AtomicU32 = AtomicU32::new(0);
/// Bounce-buffer reads and writes, and the ones that failed.
static READS: AtomicU32 = AtomicU32::new(0);
static WRITES: AtomicU32 = AtomicU32::new(0);
static BOUNCE_FAIL: AtomicU32 = AtomicU32::new(0);
/// Presents copied into a native window surface, the ones that failed, the last reason.
static PRESENTS: AtomicU32 = AtomicU32::new(0);
static PRESENT_FAIL: AtomicU32 = AtomicU32::new(0);
static PRESENT_WHY: AtomicU32 = AtomicU32::new(0);

/// `NvGdiCeWhy`: a page of a staging surface is not in the aperture now.
const WHY_PAGES: u32 = 0xf0;
/// `NvGdiCeWhy`: no memory for the page or rectangle list.
const WHY_MEMORY: u32 = 0xf1;

/// Whether the feature is in force. The knob is read once, at the first call (DriverEntry or
/// StartDevice, PASSIVE); any IRQL afterwards.
pub(crate) fn on() -> bool {
    static STATE: AtomicU32 = AtomicU32::new(u32::MAX);
    let state = STATE.load(Ordering::Relaxed);
    if state != u32::MAX {
        return state == 1;
    }
    let nvidia = crate::ddi::wddm_surface::nvidia_selected();
    let on = nvidia && {
        let knob = crate::diag::read_config_dword(crate::diag::KnobName::new(b"NvGdi"), logic::KNOB_DEFAULT);
        ALL_SURFACES.store(u32::from(knob == logic::KNOB_ALL_SURFACES), Ordering::Relaxed);
        logic::on(nvidia, knob)
    };
    STATE.store(u32::from(on), Ordering::Relaxed);
    on
}

// ── the surfaces ─────────────────────────────────────────────────────────────────────────────

/// The private data of a GDI surface that is made native. `None`: the KMD's own allocation.
pub(crate) fn describe(gdi_type: u32, width: u32, height: u32, format: u32) -> Option<[u8; logic::RECORD_BYTES]> {
    if !on() || !crate::virtio::nvda::enabled() {
        return None;
    }
    logic::record(gdi_type, width, height, format)
}

/// Count a GDI surface request ([`describe`]'s answer), once per surface.
pub(crate) fn note_described(gdi_type: u32, format: u32, native: bool) {
    match (gdi_type, native) {
        (logic::TEXTURE, true) => TEXTURES.fetch_add(1, Ordering::Relaxed),
        (logic::STAGING, true) => STAGINGS.fetch_add(1, Ordering::Relaxed),
        (logic::TEXTURE | logic::STAGING, false) => {
            OTHER_FORMAT.store(format, Ordering::Relaxed);
            OTHERS.fetch_add(1, Ordering::Relaxed)
        }
        _ => return,
    };
}

/// `NvGdi` is 2 (`logic::KNOB_ALL_SURFACES`).
static ALL_SURFACES: AtomicU32 = AtomicU32::new(0);
/// Surfaces of the user-mode driver GDI commands named, and why the last refused one was.
static D3D_SURFACES: AtomicU32 = AtomicU32::new(0);
static D3D_REFUSED: AtomicU32 = AtomicU32::new(0);

/// The executor's resource ids of native surfaces have this bit; host resource ids never do.
const NATIVE: u32 = 1 << 31;

/// The executor's resource id of native allocation `id`.
pub(crate) const fn resource_of(id: u32) -> u32 {
    NATIVE | id
}

/// The native allocation an executor's resource id names.
pub(crate) const fn native_of(resource: u32) -> Option<u32> {
    if resource & NATIVE != 0 {
        Some(resource & !NATIVE)
    } else {
        None
    }
}

/// Native allocation `id` as a surface of the GDI executor: one [`describe`] described, or a
/// 32-bit one of the user-mode driver (`logic::drawn_as`, knob value 2).
pub(crate) fn surface(id: u32) -> Option<Surface> {
    if !on() || id & NATIVE != 0 {
        return None;
    }
    let side = mem::blt_side(id)?;
    let format = match logic::drawn_as(&side) {
        Ok(format) => format,
        Err(why) => {
            D3D_REFUSED.store(why, Ordering::Relaxed);
            return None;
        }
    };
    if !mem::is_gdi(id) {
        if ALL_SURFACES.load(Ordering::Relaxed) == 0 {
            return None;
        }
        D3D_SURFACES.fetch_add(1, Ordering::Relaxed);
    }
    let s = side.surface?;
    Some(Surface {
        resource_id: resource_of(id),
        width: s.width,
        height: s.height,
        pitch: s.pitch,
        class: SurfaceClass::Vram,
        format,
        kind_bits: helios_kmd_logic::rm_standard::STD_GDISURFACE << 4 | logic::TEXTURE,
    })
}

// ── the copy engine ──────────────────────────────────────────────────────────────────────────

fn move_of(from: &Rect, to: &Rect) -> Move {
    Move {
        from: (from.left as u32, from.top as u32),
        to: (to.left as u32, to.top as u32),
        size: (to.width(), to.height()),
    }
}

/// The pages of a system surface `rows` x `pitch`, from its first one.
fn pages_of(resource: u32, pitch: u32, rows: u32) -> Result<Vec<u64>, u32> {
    let count = (u64::from(pitch) * u64::from(rows)).div_ceil(4096) as usize;
    let mut pfns = Vec::new();
    // Reserved here: `pages` appends under a spinlock.
    pfns.try_reserve_exact(count).map_err(|_| WHY_MEMORY)?;
    crate::ddi::aperture_pages::pages(resource, count, &mut pfns).ok_or(WHY_PAGES)?;
    Ok(pfns)
}

/// A surface of a command as a side of a copy; `pfns` holds a system surface's pages.
fn side_of<'a>(s: &Surface, pitch: u32, pfns: &'a [u64]) -> RectSide<'a> {
    match native_of(s.resource_id) {
        Some(id) => RectSide::Native(id),
        None => RectSide::Pages {
            resource: s.resource_id,
            pfns,
            width: s.width,
            height: s.height,
            pitch,
        },
    }
}

/// Bands of one scroll the copy engine takes: each is a launch of its own.
const MAX_BANDS: usize = 256;

/// The rectangles of a SRCCOPY BitBlt in an order that is right when both sides are one surface.
/// `None`: not for the copy engine.
fn moves_of(op: &Op, src: &Surface, dst: &Surface, sr: &Rect, dr: &Rect) -> Option<Vec<Move>> {
    let same = src.resource_id == dst.resource_id;
    // Several rectangles of one surface may read what another one writes.
    if same && op.subs.len() > 1 {
        return None;
    }
    let mut moves = Vec::new();
    moves.try_reserve(op.subs.len()).ok()?;
    for sub in &op.subs {
        let to = sub.intersect(&Rect::new(0, 0, dst.width as i32, dst.height as i32));
        let from = ga::bitblt_src(&to, dr, sr);
        if to.is_empty() {
            continue;
        }
        if from.width() != to.width() || from.height() != to.height() || !from.within(src.width, src.height) {
            return None;
        }
        if !same {
            moves.push(move_of(&from, &to));
            continue;
        }
        let mut fits = true;
        let split = ga::split_overlap(&from, &to, |a, b| {
            fits &= moves.len() < MAX_BANDS && moves.try_reserve(1).is_ok();
            if fits {
                moves.push(move_of(&a, &b));
            }
        });
        if !split || !fits {
            return None;
        }
    }
    Some(moves)
}

/// Run `op` on the copy engine if it can do it. `opaque`: the destination's alpha becomes 0xff.
/// `pitches`: the byte strides of the destination and the source as system surfaces. `false`:
/// nothing is pending and the caller takes the CPU path. PASSIVE (the executor).
pub(crate) fn run_ce(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    op: &Op,
    opaque: bool,
    pitches: (u32, u32),
) -> bool {
    let Some(dst) = op.dst else { return false };
    let reachable = |s: &Surface| match s.class {
        SurfaceClass::Vram => native_of(s.resource_id).is_some(),
        SurfaceClass::System => crate::ddi::aperture_pages::tracked(s.resource_id),
        _ => false,
    };
    let list = |s: &Surface, pitch: u32| match s.class {
        SurfaceClass::System => pages_of(s.resource_id, pitch, s.height),
        _ => Ok(Vec::new()),
    };
    let done = match (op.cmd, op.srcs[0]) {
        (Cmd::ColorFill { rop: ga::cfrop::PATCOPY, color, .. }, _) if reachable(&dst) => {
            let mut moves = Vec::new();
            if moves.try_reserve_exact(op.subs.len()).is_err() {
                return refuse(WHY_MEMORY);
            }
            for sub in &op.subs {
                let to = sub.intersect(&Rect::new(0, 0, dst.width as i32, dst.height as i32));
                if !to.is_empty() {
                    moves.push(move_of(&to, &to));
                }
            }
            let color = if opaque { color | 0xff00_0000 } else { color };
            list(&dst, pitches.0).and_then(|pfns| {
                let to = side_of(&dst, pitches.0, &pfns);
                mem::rects(passive, adapter, RectWork::Fill(color), to, &moves)?;
                FILLS.fetch_add(1, Ordering::Relaxed);
                Ok(moves.len())
            })
        }
        (Cmd::BitBlt { rop: ga::rop::SRCCOPY, src: sr, dst: dr, .. }, Some(src))
            if reachable(&dst) && reachable(&src) =>
        {
            let Some(moves) = moves_of(op, &src, &dst, &sr, &dr) else {
                CPU.fetch_add(1, Ordering::Relaxed);
                return false;
            };
            let remap = ga::copy_remap(ga::swaps_rb(&src, &dst), opaque);
            list(&src, pitches.1).and_then(|from| {
                let to = list(&dst, pitches.0)?;
                let work = RectWork::Copy(side_of(&src, pitches.1, &from), remap);
                mem::rects(passive, adapter, work, side_of(&dst, pitches.0, &to), &moves)?;
                COPIES.fetch_add(1, Ordering::Relaxed);
                Ok(moves.len())
            })
        }
        _ => {
            CPU.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    };
    match done {
        Ok(count) => {
            RECTS.fetch_add(count as u32, Ordering::Relaxed);
            true
        }
        Err(why) => refuse(why),
    }
}

fn refuse(why: u32) -> bool {
    CE_WHY.store(why, Ordering::Relaxed);
    CE_FAIL.fetch_add(1, Ordering::Relaxed);
    false
}

/// The copy of a Present into the native window surface `copy.destination`. `Err`:
/// `native_memory::fall`. PASSIVE (the Present copies' thread).
pub(crate) fn present(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    copy: &helios_kmd_logic::native_blt::Blit,
    window: &helios_kmd_logic::native_blt::Window,
) -> Result<(), u32> {
    let mut moves = [Move::default(); helios_kmd_logic::native_blt::PARTS];
    for (m, part) in moves.iter_mut().zip(&window.parts) {
        *m = Move { from: part.source, to: part.destination, size: part.size };
    }
    let moves = &moves[..window.count.min(moves.len())];
    let work = RectWork::Copy(RectSide::Native(copy.source), window.remap);
    let result = mem::rects(passive, adapter, work, RectSide::Native(copy.destination), moves);
    match result {
        Ok(()) => {
            PRESENTS.fetch_add(1, Ordering::Relaxed);
        }
        Err(why) => {
            PRESENT_WHY.store(why, Ordering::Relaxed);
            PRESENT_FAIL.fetch_add(1, Ordering::Relaxed);
        }
    }
    result
}

// ── the CPU path's windows ───────────────────────────────────────────────────────────────────

const PAGE: usize = 4096;
const BOUNCE_BYTES: usize = 4 << 20;
/// The bounce buffer's name among the mappings: no host resource has this id.
const BOUNCE_RESOURCE: u32 = 0x7fff_fff0;

/// Page-aligned nonpaged memory the copy engine reads and writes. Its pages stay mapped in the
/// paging space from the first use to [`stop`].
struct Bounce {
    /// `BOUNCE_BYTES` + one page, from the driver's nonpaged allocator; never resized.
    memory: Vec<u8>,
    /// Its first whole page.
    start: usize,
    pfns: Vec<u64>,
}

impl Bounce {
    fn new() -> Option<Self> {
        let mut memory = Vec::new();
        memory.try_reserve_exact(BOUNCE_BYTES + PAGE).ok()?;
        memory.resize(BOUNCE_BYTES + PAGE, 0u8);
        let start = memory.as_ptr().align_offset(PAGE);
        let pages = memory.get(start..start.checked_add(BOUNCE_BYTES)?)?;
        let mut pfns = Vec::new();
        pfns.try_reserve_exact(BOUNCE_BYTES / PAGE).ok()?;
        for page in pages.chunks_exact(PAGE) {
            // SAFETY: a resident (nonpaged) kernel address of this driver's own allocation.
            let physical = unsafe { MmGetPhysicalAddress(page.as_ptr() as *mut _).QuadPart };
            pfns.push(physical as u64 >> 12);
        }
        Some(Self { memory, start, pfns })
    }

    fn bytes(&mut self) -> &mut [u8] {
        &mut self.memory[self.start..self.start + BOUNCE_BYTES]
    }
}

/// The buffer while nobody uses it.
static BOUNCE: SpinLock<Option<Bounce>> = SpinLock::new(None);
/// One user at a time (the executor is the only one).
static BOUNCE_BUSY: AtomicBool = AtomicBool::new(false);

/// `rect` of native surface `id`, in bands of the bounce buffer: `band(buffer, first row, rows,
/// buffer pitch)` runs after the copy out of the surface, or before the copy into it.
fn bands(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    id: u32,
    rect: &Rect,
    reading: bool,
    mut band: impl FnMut(&mut [u8], usize, usize, usize) -> bool,
) -> bool {
    if rect.is_empty() || rect.left < 0 || rect.top < 0 {
        return false;
    }
    let pitch = (rect.width() as usize * 4).next_multiple_of(64);
    let most = BOUNCE_BYTES / pitch;
    if most == 0 || BOUNCE_BUSY.swap(true, Ordering::Acquire) {
        return false;
    }
    // A statement of its own: the lock is not held while the buffer is made.
    let idle = BOUNCE.lock().take();
    let Some(mut bounce) = idle.or_else(Bounce::new) else {
        BOUNCE_BUSY.store(false, Ordering::Release);
        return false;
    };
    let height = rect.height() as usize;
    let mut row = 0;
    let mut ok = true;
    while ok && row < height {
        let rows = most.min(height - row);
        if !reading {
            ok = band(bounce.bytes(), row, rows, pitch);
        }
        if ok {
            let at = (rect.left as u32, rect.top as u32 + row as u32);
            let size = (rect.width(), rows as u32);
            let system = RectSide::Pages {
                resource: BOUNCE_RESOURCE,
                pfns: &bounce.pfns,
                width: (pitch / 4) as u32,
                height: rows as u32,
                pitch: pitch as u32,
            };
            let native = RectSide::Native(id);
            let (from, to, m) = if reading {
                (native, system, Move { from: at, to: (0, 0), size })
            } else {
                (system, native, Move { from: (0, 0), to: at, size })
            };
            let copied = mem::rects(passive, adapter, RectWork::Copy(from, Remap::None), to, &[m]);
            if let Err(why) = copied {
                CE_WHY.store(why, Ordering::Relaxed);
                ok = false;
            }
        }
        if ok && reading {
            ok = band(bounce.bytes(), row, rows, pitch);
        }
        row += rows;
    }
    *BOUNCE.lock() = Some(bounce);
    BOUNCE_BUSY.store(false, Ordering::Release);
    ok
}

fn count(result: bool, counter: &AtomicU32) -> bool {
    let counter = if result { counter } else { &BOUNCE_FAIL };
    counter.fetch_add(1, Ordering::Relaxed);
    result
}

/// `rect` of native surface `id` into `out`, rows `row_pitch` bytes apart. PASSIVE.
pub(crate) fn read(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    id: u32,
    rect: Rect,
    out: &mut [u8],
    row_pitch: usize,
) -> bool {
    let line = rect.width() as usize * 4;
    let done = bands(passive, adapter, id, &rect, true, |buffer, first, rows, pitch| {
        (0..rows).all(|y| {
            let at = (first + y) * row_pitch;
            let (Some(to), Some(from)) = (out.get_mut(at..at + line), buffer.get(y * pitch..y * pitch + line)) else {
                return false;
            };
            to.copy_from_slice(from);
            true
        })
    });
    count(done, &READS)
}

/// `data` (rows `row_pitch` bytes apart) into `rect` of native surface `id`. PASSIVE.
pub(crate) fn write(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    id: u32,
    rect: Rect,
    data: &[u8],
    row_pitch: usize,
) -> bool {
    let line = rect.width() as usize * 4;
    let done = bands(passive, adapter, id, &rect, false, |buffer, first, rows, pitch| {
        (0..rows).all(|y| {
            let at = (first + y) * row_pitch;
            let (Some(from), Some(to)) = (data.get(at..at + line), buffer.get_mut(y * pitch..y * pitch + line)) else {
                return false;
            };
            to.copy_from_slice(from);
            true
        })
    });
    count(done, &WRITES)
}

/// The executor's thread is gone (`stop_hpd`): give the bounce buffer back. A buffer the copy
/// engine's space may still map is never freed. PASSIVE.
pub(crate) fn stop(passive: PassiveLevel, adapter: &AdapterContext) {
    if BOUNCE_BUSY.load(Ordering::Acquire) {
        return;
    }
    let idle = BOUNCE.lock().take();
    let Some(bounce) = idle else { return };
    if !mem::drop_held_pages(passive, adapter, BOUNCE_RESOURCE) {
        core::mem::forget(bounce);
    }
}

/// Mirror the counters (`hws::publish_counters`). Off: only `NvGdiOn` = 0. PASSIVE.
pub(crate) fn publish_counters() {
    let r = |c: &AtomicU32| c.load(Ordering::Relaxed);
    let rec = crate::diag::record_named_bytes;
    rec(b"NvGdiOn", u32::from(on()));
    if !on() {
        return;
    }
    rec(b"NvGdiTex", r(&TEXTURES));
    rec(b"NvGdiStg", r(&STAGINGS));
    rec(b"NvGdiOther", r(&OTHERS));
    rec(b"NvGdiOtherF", r(&OTHER_FORMAT));
    rec(b"NvGdiCopy", r(&COPIES));
    rec(b"NvGdiFill", r(&FILLS));
    rec(b"NvGdiRects", r(&RECTS));
    rec(b"NvGdiCpu", r(&CPU));
    rec(b"NvGdiCeFail", r(&CE_FAIL));
    rec(b"NvGdiCeWhy", r(&CE_WHY));
    rec(b"NvGdiRd", r(&READS));
    rec(b"NvGdiWr", r(&WRITES));
    rec(b"NvGdiBncFail", r(&BOUNCE_FAIL));
    rec(b"NvGdiPres", r(&PRESENTS));
    rec(b"NvGdiPrFail", r(&PRESENT_FAIL));
    rec(b"NvGdiPrWhy", r(&PRESENT_WHY));
    let (maps, us, max_us) = mem::rects_counters();
    rec(b"NvGdiMaps", maps);
    rec(b"NvGdiUs", us);
    rec(b"NvGdiMaxUs", max_us);
    rec(b"NvGdiD3d", r(&D3D_SURFACES));
    rec(b"NvGdiD3dNo", r(&D3D_REFUSED));
}
