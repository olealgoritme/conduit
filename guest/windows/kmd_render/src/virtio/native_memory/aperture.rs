//! The CPU host aperture of native allocations: `DxgkDdiMapCpuHostAperture` /
//! `DxgkDdiUnmapCpuHostAperture` over arbitrary page runs
//! (`helios_kmd_logic::aperture_runs` holds the rules and the table of live runs).
//!
//! # What dxgkrnl passes (dxgmms2 10.0.26100.9711, public symbols)
//!
//! `VIDMM_CPU_HOST_APERTURE::MapRange` (0x1400f36e0) is the only caller of the map DDI.
//!
//! * `pMemorySegmentPages[i]` = (segment offset / segment page size) + i (0x1400f37d6..f2).
//!   The offset is `VIDMM_PHYSICAL_ALLOC` +0x60 (`CommitResource`, 0x1400da77a) or +0x48
//!   (page tables, 0x1400f317d): the allocation's place in the SEGMENT. The indices are
//!   segment-relative and consecutive; the documentation's "allocation pages ... starting from
//!   0" is not what the code does.
//! * The aperture pages follow a free list (`CopyRangeToArray`, 0x14010195c): scattered as soon
//!   as the aperture is fragmented.
//! * One call covers the whole allocation, and `UnmapRange` (0x1400f2e9c) passes the same page
//!   array back. Partial requests are legal by contract but not sent by this build.
//! * The arrays come from PAGED pool: they are never read under a spinlock here.
//! * A failure status of either DDI is bugcheck 0x10E (0x2D map, 0x2E unmap), not a retry.
//!
//! # Where an allocation is
//!
//! VidMm maps while it commits, before any paging operation names the place, and it sends
//! NotifyResidency only for `AccessedPhysically` allocations, which native ones are not. A
//! request for the whole allocation states the base itself. For part of one it is the base of
//! the allocation's live runs (VidMm unmaps before it moves an allocation), else the last
//! NotifyResidency, else the request is refused.
//!
//! # State
//!
//! `live` is what VidMm considers mapped, `maps` what the host was asked to map. Both change
//! only under the native-memory mutex; [`settle`] brings the host in line with `live` and can be
//! repeated: whatever fails stays recorded and is tried again by the next map or unmap.

use alloc::vec::Vec;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use helios_kmd_logic::aperture_runs as ar;
use helios_kmd_logic::native_memory as nm;
use helios_kmd_logic::pg_phase::Kind;
use helios_kmd_logic::sem_watch::map_op;
use wdk_sys::ntddk::{MmMapIoSpace, MmUnmapIoSpace};
use wdk_sys::{PHYSICAL_ADDRESS, _MEMORY_CACHING_TYPE};

use super::{cpu_map_chunk, lock, release_cpu_chunk, st, Allocation, CpuChunk, Error, Io};
use crate::adapter::AdapterContext;
use crate::irql::PassiveLevel;

/// Runs mapped, ever (`ChRn`).
pub static RUNS_MAPPED: AtomicU32 = AtomicU32::new(0);
/// Releases of a host mapping that failed (`ChKept`); each is tried again by the next map or
/// unmap, and before its allocation is freed.
pub static KEPT: AtomicU32 = AtomicU32::new(0);
/// Live runs without backing now (`ChLost`): the rest of a partly unmapped run that could not
/// be mapped again. Each is tried again by the next map or unmap.
pub static LOST: AtomicU32 = AtomicU32::new(0);
/// An unmap never reached this module, so an allocation with live runs may have moved.
static UNMAP_MISSED: AtomicBool = AtomicBool::new(false);

/// One host mapping: a run of an allocation at its aperture pages.
pub(super) struct ApertureMap {
    key: u64,
    owner: u32,
    memory: u32,
    run: ar::Run,
    chunk: CpuChunk,
    /// The KMD's own view of it, 0 if there is none (only `with_cpu_range` wants it).
    kernel_va: u64,
}

impl ApertureMap {
    /// PASSIVE.
    fn drop_view(&mut self) {
        if let (true, Some(bytes)) = (self.kernel_va != 0, self.run.bytes()) {
            // SAFETY: the view `map_run` made, of exactly this length, unmapped once.
            unsafe { MmUnmapIoSpace(self.kernel_va as *mut c_void, bytes) };
        }
        self.kernel_va = 0;
    }

    /// A failed step leaves the rest in `chunk` for another try.
    fn release(&mut self, io: &Io<'_>) -> Result<(), Error> {
        self.drop_view();
        release_cpu_chunk(io, self.memory, &mut self.chunk)
    }

    fn view_of(&self, owner: u32, offset: u64, len: u64) -> Option<u64> {
        if self.owner != owner || self.kernel_va == 0 {
            return None;
        }
        let skip = offset.checked_sub(self.run.memory_offset()?)?;
        if skip.checked_add(len)? > self.run.bytes()? {
            return None;
        }
        self.kernel_va.checked_add(skip)
    }
}

pub(super) struct Aperture {
    live: ar::Table,
    /// Sorted by key: keys only grow.
    maps: Vec<ApertureMap>,
    last_key: u64,
    /// Guest-physical base of the aperture, from the last map request.
    gpa: u64,
}

impl Aperture {
    pub(super) const fn new() -> Self {
        Self {
            live: ar::Table::new(),
            maps: Vec::new(),
            last_key: ar::UNBACKED,
            gpa: 0,
        }
    }

    /// The KMD's view of `[offset, offset + len)` of allocation `owner`, if one mapping shows
    /// all of it.
    pub(super) fn view_of(&self, owner: u32, offset: u64, len: u64) -> Option<u64> {
        self.maps.iter().find_map(|m| m.view_of(owner, offset, len))
    }

    /// The allocation's first segment page as far as the driver knows it (module doc).
    fn known_base(&self, allocation: &Allocation) -> Option<u64> {
        if self.live.owns_any(allocation.id) {
            return allocation.segment_base;
        }
        let (address, _) = allocation.resident?;
        (address & (nm::PAGE_BYTES - 1) == 0).then_some(address >> ar::PAGE_SHIFT)
    }

    /// Whether the host still maps something at the aperture pages of `run`.
    fn occupied(&self, run: ar::Run) -> bool {
        self.maps.iter().any(|m| {
            m.chunk.host_id != 0
                && m.run.aperture_page < run.aperture_end()
                && run.aperture_page < m.run.aperture_end()
        })
    }
}

/// The aperture as the segment descriptor declares it.
#[derive(Clone, Copy)]
pub struct Window {
    pub gpa: u64,
    pub bytes: u64,
}

pub enum MapError {
    Request(ar::Refusal),
    Memory(Error),
}

impl MapError {
    /// For diagnostics: 1 + the memory error, or 0x100 | the refusal.
    pub const fn code(&self) -> u32 {
        match self {
            Self::Request(refusal) => 0x100 | *refusal as u32,
            Self::Memory(error) => 1 + *error as u32,
        }
    }

    /// Whether the same request may succeed a moment later.
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::Memory(Error::Host | Error::Busy))
    }
}

impl From<ar::Refusal> for MapError {
    fn from(refusal: ar::Refusal) -> Self {
        Self::Request(refusal)
    }
}

impl From<Error> for MapError {
    fn from(error: Error) -> Self {
        Self::Memory(error)
    }
}

fn table_error(error: ar::TableError) -> Error {
    match error {
        ar::TableError::Overlap => Error::Invalid,
        ar::TableError::Full | ar::TableError::NoMemory => Error::NoMemory,
    }
}

/// Ask the host for one run. The caller publishes it.
fn map_run(
    io: &Io<'_>,
    allocation: &Allocation,
    run: ar::Run,
    window: u64,
) -> Result<ApertureMap, Error> {
    let offset = run.memory_offset().ok_or(Error::Invalid)?;
    let len = run.bytes().ok_or(Error::Invalid)?;
    if offset
        .checked_add(len)
        .is_none_or(|end| end > allocation.size)
    {
        return Err(Error::Invalid);
    }
    let gpa = ar::aperture_gpa(window, run.aperture_page).ok_or(Error::WrongAddress)?;
    let chunk = cpu_map_chunk(io, allocation, offset, len, Some(gpa))?;
    // SAFETY: a zeroed PHYSICAL_ADDRESS is a valid one.
    let mut pa: PHYSICAL_ADDRESS = unsafe { core::mem::zeroed() };
    pa.QuadPart = gpa as i64;
    // SAFETY: PASSIVE; the host placed `len` bytes at this address just now. Null is allowed:
    // the aperture mapping stands without the KMD's own view. Write-combined, as dxgkrnl maps the
    // same pages into the application: Windows gives every mapping of a physical page the caching
    // of its first one, so an uncached view here makes the application's writes uncached too.
    let kernel_va = unsafe { MmMapIoSpace(pa, len, _MEMORY_CACHING_TYPE::MmWriteCombined) } as u64;
    Ok(ApertureMap {
        key: ar::UNBACKED,
        owner: allocation.id,
        memory: allocation.memory,
        run,
        chunk,
        kernel_va,
    })
}

/// Map `run` and record it: as a new live run, or (`again`) as the backing of one that is live
/// without any. Room is made first, so nothing the host mapped goes unrecorded.
fn map_and_record(
    io: &Io<'_>,
    allocation: &Allocation,
    run: ar::Run,
    window: u64,
    again: bool,
) -> Result<(), Error> {
    {
        let mut state = st();
        state
            .aperture
            .maps
            .try_reserve(1)
            .map_err(|_| Error::NoMemory)?;
        if !again {
            state.aperture.live.admit(run).map_err(table_error)?;
        }
        if state.aperture.occupied(run) {
            // A mapping the host would not release. Mapping over it would let its later
            // release take the new pages away.
            return Err(Error::Busy);
        }
    }
    let mut map = map_run(io, allocation, run, window)?;
    let mut state = st();
    let aperture = &mut state.aperture;
    aperture.last_key += 1;
    let key = aperture.last_key;
    map.key = key;
    // Recorded whatever the table says: a mapping without live pages is released by `settle`.
    aperture.maps.push(map);
    let live = if again {
        aperture.live.back(run, key)
    } else {
        aperture.live.insert(run, allocation.id, key).is_ok()
    };
    if !live {
        return Err(Error::Invalid);
    }
    RUNS_MAPPED.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Bring the host in line with the live runs: release every mapping with unmapped pages, then
/// map the live pieces such a mapping also showed again (the host cannot shrink a mapping, so
/// these pages have no backing in between). `only`: the mappings of one allocation, released
/// and nothing mapped. What fails stays recorded. False if live pages lost their backing here
/// and not every live page has one again.
fn settle(io: &Io<'_>, only: Option<u32>) -> bool {
    let mut after = ar::UNBACKED;
    let mut orphans = 0;
    loop {
        let next = {
            let mut state = st();
            let aperture = &mut state.aperture;
            let live = &aperture.live;
            let at = aperture.maps.iter().position(|m| {
                m.key > after
                    && only.is_none_or(|owner| m.owner == owner)
                    && live.fate(m.key, m.run) != ar::Fate::Keep
            });
            at.map(|at| aperture.maps.remove(at))
        };
        let Some(mut map) = next else {
            break;
        };
        after = map.key;
        let released = map.release(io);
        let mut state = st();
        let aperture = &mut state.aperture;
        // `host_id` 0: the host let go of the pages, even if a later step failed.
        if released.is_ok() || map.chunk.host_id == 0 {
            orphans += aperture.live.orphan(map.key, map.run);
        }
        if released.is_err() {
            KEPT.fetch_add(1, Ordering::Relaxed);
            let at = aperture.maps.partition_point(|m| m.key < map.key);
            aperture.maps.insert(at, map);
        }
    }
    if only.is_some() {
        return orphans == 0;
    }
    let mut from = 0;
    loop {
        let (live, allocation, window) = {
            let state = st();
            let Some(live) = state.aperture.live.unbacked(from) else {
                break;
            };
            let allocation = state.allocation(live.owner).map(Allocation::rm_view);
            (live, allocation, state.aperture.gpa)
        };
        from = live.run.aperture_end();
        if let Ok(allocation) = allocation {
            let _ = map_and_record(io, &allocation, live.run, window, true);
        }
    }
    let lost = st().aperture.live.unbacked_len();
    LOST.store(lost as u32, Ordering::Relaxed);
    orphans == 0 || lost == 0
}

/// An unmap arrived above PASSIVE and was not carried out. Any IRQL.
pub fn note_missed_unmap() {
    UNMAP_MISSED.store(true, Ordering::Release);
}

/// Show pages of native allocation `id` at aperture pages. All of the request or none of it:
/// success means every page is backed. `aperture` and `memory` are dxgkrnl's arrays.
///
/// Pages of the request that are live belong to a mapping whose unmap never reached the host
/// (it came above PASSIVE); VidMm has handed them out again, so they are unmapped first.
pub fn map_aperture(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    id: u32,
    window: Window,
    aperture: &[u32],
    memory: &[u64],
) -> Result<(), MapError> {
    let mapped = map_request(passive, adapter, id, window, aperture, memory);
    let (op, d) = match &mapped {
        Ok(gpa) => (map_op::APERTURE_MAP, (*gpa >> ar::PAGE_SHIFT) as u32),
        Err(error) => (map_op::APERTURE_MAP_FAIL, error.code()),
    };
    crate::ddi::sem_watch::note_map(id, op, aperture.first().copied().unwrap_or(0), d);
    mapped.map(|_| ())
}

/// [`map_aperture`]; the guest-physical address of the first page.
fn map_request(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    id: u32,
    window: Window,
    aperture: &[u32],
    memory: &[u64],
) -> Result<u64, MapError> {
    let _guard = lock(passive, Kind::ApertureMap)?;
    let client = st().client()?;
    let io = Io {
        passive,
        adapter,
        client,
    };
    let (allocation, known) = {
        let mut state = st();
        if UNMAP_MISSED.swap(false, Ordering::AcqRel) {
            for allocation in state.allocations.iter_mut() {
                allocation.segment_base = None;
            }
        }
        let allocation = state.allocation(id)?;
        (allocation.rm_view(), state.aperture.known_base(allocation))
    };
    if allocation.system_memory != 0 {
        // Its pages are the guest's own; nothing would back the aperture.
        return Err(Error::Unsupported.into());
    }
    let request = ar::MapRequest::new(
        aperture,
        memory,
        known,
        ar::pages_of(allocation.size),
        window.bytes >> ar::PAGE_SHIFT,
    )?;
    let first = aperture.first().map_or(0, |&page| u64::from(page));
    let gpa = ar::aperture_gpa(window.gpa, first).ok_or(Error::WrongAddress)?;
    st().aperture.gpa = window.gpa;
    for (page, pages) in ar::spans(aperture) {
        st().aperture.live.unmap(page, pages).map_err(table_error)?;
    }
    let _ = settle(&io, None);

    let mut done = 0usize;
    let mut failed = None;
    for run in request.runs() {
        if let Err(error) = map_and_record(&io, &allocation, run, window.gpa, false) {
            failed = Some(error);
            break;
        }
        done += 1;
    }
    if let Some(error) = failed {
        for run in request.runs().take(done) {
            // Exactly a run inserted above: this needs no room and cannot fail.
            let _ = st().aperture.live.unmap(run.aperture_page, run.pages);
        }
        let _ = settle(&io, None);
        return Err(error.into());
    }
    st().allocation_mut(id)?.segment_base = Some(request.base());
    Ok(gpa)
}

/// Unmap aperture pages, any subset of what was mapped. True: the first page showed a native
/// allocation; false: it did not, and the caller resolves it as a Helios blob.
///
/// Success also when the host did not release a mapping none of whose pages are live any more
/// ([`KEPT`]): VidMm is done with the pages, and the mapping is released before they or the
/// allocation are used again. An error if pages that stay mapped lost their backing.
pub fn unmap_aperture(
    passive: PassiveLevel,
    adapter: &AdapterContext,
    aperture: &[u32],
) -> Result<bool, Error> {
    let Some(&first) = aperture.first() else {
        return Ok(false);
    };
    // Without the mutex: a Helios unmap never waits for native memory work. VidMm does not
    // map and unmap the same pages at once.
    let native = st().aperture.live.is_live(u64::from(first));
    let mut owner = None;
    for (page, pages) in ar::spans(aperture) {
        owner = st()
            .aperture
            .live
            .touched(page, pages)
            .first()
            .map(|l| l.owner);
        if owner.is_some() {
            break;
        }
    }
    let Some(owner) = owner else {
        return Ok(false);
    };

    let _guard = lock(passive, Kind::ApertureUnmap)?;
    let client = st().client()?;
    let io = Io {
        passive,
        adapter,
        client,
    };
    let mut result = Ok(native);
    for (page, pages) in ar::spans(aperture) {
        let unmapped = st().aperture.live.unmap(page, pages);
        if let Err(error) = unmapped {
            result = Err(table_error(error));
        }
    }
    if !settle(&io, None) {
        result = Err(Error::Host);
    }
    crate::ddi::sem_watch::note_map(
        owner,
        map_op::APERTURE_UNMAP,
        first,
        result.as_ref().err().map_or(0, |e| 1 + *e as u32),
    );
    result
}

/// Release every aperture mapping of allocation `id`, which is being destroyed. An error if the
/// host kept one: it stays recorded and the RM memory must not be freed yet. Under the mutex.
pub(super) fn release_owner(io: &Io<'_>, id: u32) -> Result<(), Error> {
    st().aperture.live.drop_owner(id);
    let _ = settle(io, Some(id));
    if st().aperture.maps.iter().any(|m| m.owner == id) {
        Err(Error::Host)
    } else {
        Ok(())
    }
}

/// The transport is gone and the host's mappings with it: drop the records and the KMD's own
/// views, of one allocation or (`None`) of all. PASSIVE.
pub(super) fn forget_maps(only: Option<u32>) {
    if let Some(id) = only {
        st().aperture.live.drop_owner(id);
    } else {
        let live = core::mem::take(&mut st().aperture.live);
        drop(live);
    }
    loop {
        let next = {
            let mut state = st();
            let maps = &mut state.aperture.maps;
            let at = maps
                .iter()
                .position(|m| only.is_none_or(|owner| m.owner == owner));
            at.map(|at| maps.remove(at))
        };
        let Some(mut map) = next else {
            break;
        };
        map.drop_view();
    }
}
