//! CPU host aperture runs: which aperture page shows which page of which native allocation.
//!
//! `DxgkDdiMapCpuHostAperture` hands the driver two parallel arrays, aperture page indices and
//! memory page indices, and `DxgkDdiUnmapCpuHostAperture` an array of aperture page indices.
//! The aperture pages of one request need not be consecutive (VidMm takes them from a free
//! list), and nothing in the contract makes a request cover a whole allocation or an unmap
//! match an earlier map. The host maps contiguous pieces only, so:
//!
//! * [`MapRequest`] checks a map request completely before anything is mapped, then splits it
//!   into [`Run`]s: a run goes on only while the aperture page and the memory page both advance
//!   by one, up to [`MAX_RUN_PAGES`].
//! * [`Table`] holds what VidMm considers mapped (disjoint live runs), and says for a host
//!   mapping whether its pages are all still live, all gone, or partly gone ([`Fate`]).
//!
//! # What the memory pages are
//!
//! Page indices from the start of the SEGMENT, not of the allocation (the evidence is in
//! `kmd_render/src/virtio/native_memory/aperture.rs`). RM memory is addressed by offset inside
//! the allocation, so the allocation's own first segment page (`base`) is needed. A request for
//! exactly the allocation's page count over consecutive memory pages covers the allocation, so
//! its first page IS the base ([`whole_allocation_base`]); this holds whatever the origin of
//! the indices is. Any other request needs a base the caller knows, and is refused without one.

extern crate alloc;

use alloc::vec::Vec;

pub const PAGE_SHIFT: u32 = 12;
/// Pages in the largest single host mapping (`nvrm::MAX_MAP_BYTES`, 256 MiB).
pub const MAX_RUN_PAGES: u64 = (256 << 20) >> PAGE_SHIFT;
/// Most live runs. Steel Nomad D3D12 keeps more than 2048, and VidMm bugchecks (0x10E/0x2D)
/// when a map is refused. Each run holds a host file and a mapping of the KMD's RM client; half
/// of what one client may own (`rm_limits`) stays free for everything else.
pub const MAX_LIVE_RUNS: usize = 8192;
const _: () = assert!(MAX_LIVE_RUNS * 2 <= crate::rm_limits::HANDLES.per_owner_max);
const _: () = assert!(MAX_LIVE_RUNS * 2 <= crate::rm_limits::MAPS.per_owner_max);

/// `pages` consecutive aperture pages showing as many consecutive pages of an allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub aperture_page: u64,
    /// From the start of the allocation.
    pub memory_page: u64,
    pub pages: u64,
}

impl Run {
    pub const fn aperture_end(&self) -> u64 {
        self.aperture_page.saturating_add(self.pages)
    }

    pub const fn memory_offset(&self) -> Option<u64> {
        self.memory_page.checked_mul(1 << PAGE_SHIFT)
    }

    pub const fn bytes(&self) -> Option<u64> {
        self.pages.checked_mul(1 << PAGE_SHIFT)
    }

    /// The part of the run from its page `skip` on, `pages` long at most.
    const fn part(&self, skip: u64, pages: u64) -> Self {
        let left = self.pages.saturating_sub(skip);
        Self {
            aperture_page: self.aperture_page.saturating_add(skip),
            memory_page: self.memory_page.saturating_add(skip),
            pages: if pages < left { pages } else { left },
        }
    }
}

/// Guest-physical address of an aperture page, in an aperture of `aperture_bytes` at `base`.
/// The one place an aperture page becomes an address.
pub const fn aperture_gpa(base: u64, page: u64) -> Option<u64> {
    match page.checked_mul(1 << PAGE_SHIFT) {
        Some(offset) => base.checked_add(offset),
        None => None,
    }
}

/// Why a map request is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No pages, or arrays of different lengths.
    Empty,
    /// Part of an allocation whose place in the segment is not known.
    UnknownBase,
    /// An aperture page outside the declared aperture.
    ApertureBounds,
    /// A memory page outside the allocation.
    MemoryBounds,
}

/// Pages that hold `bytes`.
pub const fn pages_of(bytes: u64) -> u64 {
    bytes.div_ceil(1 << PAGE_SHIFT)
}

/// The allocation's first segment page, when the request covers the whole allocation: as many
/// pages as it has, consecutive.
pub fn whole_allocation_base(memory: &[u64], allocation_pages: u64) -> Option<u64> {
    let first = *memory.first()?;
    if memory.len() as u64 != allocation_pages {
        return None;
    }
    memory
        .iter()
        .zip(0u64..)
        .all(|(&page, i)| first.checked_add(i) == Some(page))
        .then_some(first)
}

/// A map request whose every page is inside the aperture and inside the allocation.
#[derive(Clone, Copy, Debug)]
pub struct MapRequest<'a> {
    aperture: &'a [u32],
    memory: &'a [u64],
    base: u64,
}

impl<'a> MapRequest<'a> {
    /// `known_base`: the allocation's first segment page where the caller knows it. A request
    /// for the whole allocation states it itself, and wins.
    pub fn new(
        aperture: &'a [u32],
        memory: &'a [u64],
        known_base: Option<u64>,
        allocation_pages: u64,
        aperture_pages: u64,
    ) -> Result<Self, Refusal> {
        if aperture.is_empty() || aperture.len() != memory.len() {
            return Err(Refusal::Empty);
        }
        if aperture
            .iter()
            .any(|&page| u64::from(page) >= aperture_pages)
        {
            return Err(Refusal::ApertureBounds);
        }
        let base = whole_allocation_base(memory, allocation_pages)
            .or(known_base)
            .ok_or(Refusal::UnknownBase)?;
        let inside = |&page: &u64| page.checked_sub(base).is_some_and(|p| p < allocation_pages);
        if !memory.iter().all(inside) {
            return Err(Refusal::MemoryBounds);
        }
        Ok(Self {
            aperture,
            memory,
            base,
        })
    }

    /// The allocation's first segment page.
    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn runs(&self) -> Runs<'a> {
        Runs {
            request: *self,
            at: 0,
            max: MAX_RUN_PAGES,
        }
    }
}

/// The runs of a [`MapRequest`], in request order.
#[derive(Clone, Debug)]
pub struct Runs<'a> {
    request: MapRequest<'a>,
    at: usize,
    max: u64,
}

impl Runs<'_> {
    fn pair(&self, i: usize) -> Option<(u64, u64)> {
        let aperture = u64::from(*self.request.aperture.get(i)?);
        let memory = self.request.memory.get(i)?.checked_sub(self.request.base)?;
        Some((aperture, memory))
    }
}

impl Iterator for Runs<'_> {
    type Item = Run;

    fn next(&mut self) -> Option<Run> {
        let (aperture_page, memory_page) = self.pair(self.at)?;
        self.at += 1;
        let mut pages = 1u64;
        while pages < self.max
            && self.pair(self.at) == Some((aperture_page + pages, memory_page + pages))
        {
            self.at += 1;
            pages += 1;
        }
        Some(Run {
            aperture_page,
            memory_page,
            pages,
        })
    }
}

/// The spans (first page, pages) of consecutive pages in an unmap request's array.
pub fn spans(aperture: &[u32]) -> impl Iterator<Item = (u64, u64)> + '_ {
    let mut at = 0usize;
    core::iter::from_fn(move || {
        let first = u64::from(*aperture.get(at)?);
        at += 1;
        let mut pages = 1u64;
        while aperture.get(at).map(|&page| u64::from(page)) == Some(first + pages) {
            at += 1;
            pages += 1;
        }
        Some((first, pages))
    })
}

/// A live run: VidMm mapped it and has not unmapped it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Live {
    pub run: Run,
    /// The allocation.
    pub owner: u32,
    /// The host mapping that backs it; [`UNBACKED`] when the one that did is gone.
    pub key: u64,
}

/// [`Live::key`] of a run no host mapping backs. Never the key of a mapping.
pub const UNBACKED: u64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableError {
    /// The pages are live already, or the run is empty.
    Overlap,
    /// [`MAX_LIVE_RUNS`].
    Full,
    NoMemory,
}

/// What must happen to a host mapping for the host to show exactly the live pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Every page it maps is live.
    Keep,
    /// None is: release it.
    Release,
    /// Some are: release it and map the live pieces again. The host cannot shrink a mapping.
    Split,
}

/// The live runs, sorted by aperture page and disjoint.
#[derive(Debug, Default)]
pub struct Table {
    live: Vec<Live>,
}

impl Table {
    pub const fn new() -> Self {
        Self { live: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// The live runs that touch `[page, page + pages)`: what an unmap of them concerns.
    pub fn touched(&self, page: u64, pages: u64) -> &[Live] {
        let end = page.saturating_add(pages);
        let from = self.live.partition_point(|l| l.run.aperture_end() <= page);
        let rest = self.live.get(from..).unwrap_or(&[]);
        let n = rest.partition_point(|l| l.run.aperture_page < end);
        if pages == 0 {
            return &[];
        }
        rest.get(..n).unwrap_or(&[])
    }

    pub fn is_live(&self, page: u64) -> bool {
        !self.touched(page, 1).is_empty()
    }

    pub fn owns_any(&self, owner: u32) -> bool {
        self.live.iter().any(|l| l.owner == owner)
    }

    /// Whether `run` could be inserted now; makes the room for it, so that the
    /// [`Table::insert`] after the host mapped it cannot fail.
    pub fn admit(&mut self, run: Run) -> Result<(), TableError> {
        if run.pages == 0 || !self.touched(run.aperture_page, run.pages).is_empty() {
            return Err(TableError::Overlap);
        }
        if self.live.len() >= MAX_LIVE_RUNS {
            return Err(TableError::Full);
        }
        self.live.try_reserve(1).map_err(|_| TableError::NoMemory)
    }

    pub fn insert(&mut self, run: Run, owner: u32, key: u64) -> Result<(), TableError> {
        self.admit(run)?;
        let at = self
            .live
            .partition_point(|l| l.run.aperture_page < run.aperture_page);
        self.live.insert(at, Live { run, owner, key });
        Ok(())
    }

    /// Take `[page, page + pages)` out of the live runs; pages that are not live are ignored.
    /// Returns how many were live. What remains of a run keeps its owner and key. On an error
    /// (the middle of a run was named and there is no room for its second half) nothing
    /// changed.
    pub fn unmap(&mut self, page: u64, pages: u64) -> Result<u64, TableError> {
        let end = page.saturating_add(pages);
        let count = self.touched(page, pages).len();
        if count == 0 {
            return Ok(0);
        }
        let from = self.live.partition_point(|l| l.run.aperture_end() <= page);
        let mut removed = 0u64;
        if let (1, Some(whole)) = (count, self.live.get(from).copied()) {
            if whole.run.aperture_page < page && whole.run.aperture_end() > end {
                if self.live.len() >= MAX_LIVE_RUNS {
                    return Err(TableError::Full);
                }
                self.live.try_reserve(1).map_err(|_| TableError::NoMemory)?;
                let head = page - whole.run.aperture_page;
                let tail = whole.run.part(head + pages, u64::MAX);
                if let Some(entry) = self.live.get_mut(from) {
                    entry.run = whole.run.part(0, head);
                }
                self.live.insert(from + 1, Live { run: tail, ..whole });
                return Ok(pages);
            }
        }
        // At most the first run keeps a head and the last one a tail.
        for live in self.live.iter_mut().skip(from).take(count) {
            let run = live.run;
            let head = page.saturating_sub(run.aperture_page);
            let tail = run.aperture_end().saturating_sub(end);
            live.run = if head != 0 {
                run.part(0, head)
            } else {
                run.part(run.pages.saturating_sub(tail), tail)
            };
            removed += run.pages - live.run.pages;
        }
        self.live.retain(|l| l.run.pages != 0);
        Ok(removed)
    }

    /// Every live run of `owner` is gone (its allocation is being destroyed).
    pub fn drop_owner(&mut self, owner: u32) {
        self.live.retain(|l| l.owner != owner);
    }

    /// What must happen to host mapping `key` of `run`.
    pub fn fate(&self, key: u64, run: Run) -> Fate {
        let mut pieces = self
            .touched(run.aperture_page, run.pages)
            .iter()
            .filter(|l| l.key == key);
        match (pieces.next(), pieces.next()) {
            (None, _) => Fate::Release,
            (Some(only), None) if only.run == run => Fate::Keep,
            _ => Fate::Split,
        }
    }

    /// Host mapping `key` of `run` shows nothing any more: its live pieces have no backing.
    /// Returns how many there are.
    pub fn orphan(&mut self, key: u64, run: Run) -> usize {
        let from = self
            .live
            .partition_point(|l| l.run.aperture_end() <= run.aperture_page);
        let mut n = 0;
        for live in self.live.iter_mut().skip(from) {
            if live.run.aperture_page >= run.aperture_end() {
                break;
            }
            if live.key == key {
                live.key = UNBACKED;
                n += 1;
            }
        }
        n
    }

    /// The first live run at or after aperture page `from` that no host mapping backs.
    pub fn unbacked(&self, from: u64) -> Option<Live> {
        self.live
            .iter()
            .find(|l| l.key == UNBACKED && l.run.aperture_page >= from)
            .copied()
    }

    /// How many live runs no host mapping backs.
    pub fn unbacked_len(&self) -> usize {
        self.live.iter().filter(|l| l.key == UNBACKED).count()
    }

    /// Host mapping `key` now backs the unbacked live run `run`. False if there is no such run.
    pub fn back(&mut self, run: Run, key: u64) -> bool {
        match self
            .live
            .iter_mut()
            .find(|l| l.run == run && l.key == UNBACKED)
        {
            Some(live) => {
                live.key = key;
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec;

    const fn run(aperture_page: u64, memory_page: u64, pages: u64) -> Run {
        Run {
            aperture_page,
            memory_page,
            pages,
        }
    }

    fn runs(aperture: &[u32], memory: &[u64], base: u64) -> Vec<Run> {
        MapRequest::new(aperture, memory, Some(base), 1 << 40, 1 << 32)
            .unwrap()
            .runs()
            .collect()
    }

    fn live(t: &Table) -> Vec<(u64, u64, u64, u32, u64)> {
        t.live
            .iter()
            .map(|l| {
                (
                    l.run.aperture_page,
                    l.run.memory_page,
                    l.run.pages,
                    l.owner,
                    l.key,
                )
            })
            .collect()
    }

    #[test]
    fn a_run_needs_both_pages_to_advance() {
        assert_eq!(
            runs(&[4, 5, 6, 7, 9, 10], &[100, 101, 200, 201, 202, 203], 100),
            [run(4, 0, 2), run(6, 100, 2), run(9, 102, 2)]
        );
        // Aperture pages out of order, memory pages repeated.
        assert_eq!(
            runs(&[7, 6, 5], &[1, 2, 3], 0),
            [run(7, 1, 1), run(6, 2, 1), run(5, 3, 1)]
        );
        assert_eq!(runs(&[1, 2], &[9, 9], 0), [run(1, 9, 1), run(2, 9, 1)]);
    }

    #[test]
    fn the_last_aperture_page_does_not_wrap() {
        assert_eq!(
            runs(&[u32::MAX, 0], &[0, 1], 0),
            [run(0xffff_ffff, 0, 1), run(0, 1, 1)]
        );
        let all: Vec<_> = spans(&[1, 2, 3, 7, 8, u32::MAX, 0]).collect();
        assert_eq!(all, [(1, 3), (7, 2), (0xffff_ffff, 1), (0, 1)]);
        assert_eq!(spans(&[]).count(), 0);
    }

    #[test]
    fn runs_are_capped() {
        let n = MAX_RUN_PAGES as u32 * 2 + 3;
        let aperture: Vec<u32> = (0..n).collect();
        let memory: Vec<u64> = (0..u64::from(n)).map(|i| i + 50).collect();
        let r = MapRequest::new(&aperture, &memory, None, u64::from(n), u64::from(n)).unwrap();
        assert_eq!(r.base(), 50);
        let got: Vec<_> = r.runs().collect();
        assert_eq!(
            got,
            [
                run(0, 0, MAX_RUN_PAGES),
                run(MAX_RUN_PAGES, MAX_RUN_PAGES, MAX_RUN_PAGES),
                run(2 * MAX_RUN_PAGES, 2 * MAX_RUN_PAGES, 3)
            ]
        );
        assert_eq!(got[0].bytes(), Some(256 << 20));
    }

    #[test]
    fn a_whole_allocation_states_its_own_base() {
        let whole = [40u64, 41, 42];
        assert_eq!(whole_allocation_base(&whole, 3), Some(40));
        // The same rule with allocation-relative indices gives 0.
        assert_eq!(whole_allocation_base(&[0, 1, 2], 3), Some(0));
        // It wins over a base recorded before the allocation moved.
        let r = MapRequest::new(&[9, 3, 4], &whole, Some(7), 3, 10).unwrap();
        assert_eq!(r.runs().collect::<Vec<_>>(), [run(9, 0, 1), run(3, 1, 2)]);
        // Fewer pages, more pages, a repeat, a gap, a permutation: not provable.
        assert_eq!(whole_allocation_base(&whole, 4), None);
        assert_eq!(whole_allocation_base(&whole, 2), None);
        assert_eq!(whole_allocation_base(&[40, 40, 41], 3), None);
        assert_eq!(whole_allocation_base(&[40, 41, 43], 3), None);
        assert_eq!(whole_allocation_base(&[41, 40, 42], 3), None);
        assert_eq!(whole_allocation_base(&[u64::MAX, 0], 2), None);
        assert_eq!(whole_allocation_base(&[], 0), None);
    }

    #[test]
    fn requests_outside_the_bounds_are_refused() {
        let new = |a: &[u32], m: &[u64], base| MapRequest::new(a, m, base, 4, 10).map(|r| r.base());
        assert_eq!(new(&[], &[], Some(0)), Err(Refusal::Empty));
        assert_eq!(new(&[1], &[1, 2], Some(0)), Err(Refusal::Empty));
        assert_eq!(new(&[1], &[100], None), Err(Refusal::UnknownBase));
        assert_eq!(new(&[9], &[100], Some(100)), Ok(100));
        assert_eq!(new(&[10], &[100], Some(100)), Err(Refusal::ApertureBounds));
        assert_eq!(
            new(&[0, u32::MAX], &[100, 101], Some(100)),
            Err(Refusal::ApertureBounds)
        );
        assert_eq!(new(&[0], &[103], Some(100)), Ok(100));
        assert_eq!(new(&[0], &[104], Some(100)), Err(Refusal::MemoryBounds));
        assert_eq!(new(&[0], &[99], Some(100)), Err(Refusal::MemoryBounds));
        assert_eq!(new(&[0], &[u64::MAX], Some(0)), Err(Refusal::MemoryBounds));
        // Five pages of a four-page allocation.
        assert_eq!(
            new(&[0, 1, 2, 3, 4], &[0, 1, 2, 3, 4], Some(0)),
            Err(Refusal::MemoryBounds)
        );
    }

    #[test]
    fn addresses_and_sizes() {
        assert_eq!(aperture_gpa(0x10_0000_0000, 3), Some(0x10_0000_3000));
        assert_eq!(aperture_gpa(u64::MAX, 1), None);
        assert_eq!(aperture_gpa(0, u64::MAX), None);
        assert_eq!(run(1, 2, 3).memory_offset(), Some(0x2000));
        assert_eq!(run(1, u64::MAX, 3).memory_offset(), None);
        assert_eq!(run(1, 2, u64::MAX).bytes(), None);
        assert_eq!(
            (pages_of(0), pages_of(1), pages_of(4096), pages_of(4097)),
            (0, 1, 1, 2)
        );
        assert_eq!(pages_of(u64::MAX), 1 << 52);
    }

    #[test]
    fn insert_keeps_order_and_refuses_overlap() {
        let mut t = Table::new();
        t.insert(run(20, 0, 5), 1, 1).unwrap();
        t.insert(run(10, 0, 5), 2, 2).unwrap();
        t.insert(run(15, 0, 5), 3, 3).unwrap();
        assert_eq!(
            live(&t),
            [(10, 0, 5, 2, 2), (15, 0, 5, 3, 3), (20, 0, 5, 1, 1)]
        );
        for bad in [
            run(9, 0, 2),
            run(12, 0, 1),
            run(24, 0, 9),
            run(0, 0, 100),
            run(50, 0, 0),
        ] {
            assert_eq!(t.insert(bad, 9, 9), Err(TableError::Overlap));
        }
        t.insert(run(9, 0, 1), 9, 9).unwrap();
        t.insert(run(25, 0, 1), 9, 10).unwrap();
        assert_eq!(t.len(), 5);
        assert!(t.is_live(9) && t.is_live(25) && !t.is_live(8) && !t.is_live(26));
    }

    #[test]
    fn touched_names_the_runs_an_unmap_concerns() {
        let mut t = Table::new();
        for (k, at) in [10u64, 20, 30].into_iter().enumerate() {
            t.insert(run(at, 0, 5), 1, k as u64 + 1).unwrap();
        }
        let keys = |p, n| t.touched(p, n).iter().map(|l| l.key).collect::<Vec<_>>();
        assert_eq!(keys(14, 7), [1, 2]);
        assert_eq!(keys(15, 5), []);
        assert_eq!(keys(0, u64::MAX), [1, 2, 3]);
        assert_eq!(keys(34, 1), [3]);
        assert_eq!(keys(12, 0), []);
        assert_eq!(keys(u64::MAX, 5), []);
    }

    #[test]
    fn unmap_leaves_the_rest_of_a_run() {
        let fresh = || {
            let mut t = Table::new();
            t.insert(run(100, 7, 10), 3, 5).unwrap();
            t
        };
        let cases: [(u64, u64, u64, Vec<(u64, u64, u64)>); 7] = [
            (100, 10, 10, vec![]),
            (90, 100, 10, vec![]),
            (100, 4, 4, vec![(104, 11, 6)]),
            (106, 4, 4, vec![(100, 7, 6)]),
            (106, 40, 4, vec![(100, 7, 6)]),
            (103, 2, 2, vec![(100, 7, 3), (105, 12, 5)]),
            (110, 4, 0, vec![(100, 7, 10)]),
        ];
        for (page, pages, removed, left) in cases {
            let mut t = fresh();
            assert_eq!(t.unmap(page, pages), Ok(removed), "{page}+{pages}");
            let got: Vec<_> = live(&t).iter().map(|l| (l.0, l.1, l.2)).collect();
            assert_eq!(got, left, "{page}+{pages}");
            assert!(live(&t).iter().all(|l| (l.3, l.4) == (3, 5)));
        }
    }

    #[test]
    fn unmap_across_runs_and_twice() {
        let mut t = Table::new();
        t.insert(run(10, 0, 5), 1, 1).unwrap();
        t.insert(run(15, 0, 5), 2, 2).unwrap();
        t.insert(run(30, 0, 5), 3, 3).unwrap();
        assert_eq!(t.unmap(13, 19), Ok(2 + 5 + 2));
        assert_eq!(live(&t), [(10, 0, 3, 1, 1), (32, 2, 3, 3, 3)]);
        assert_eq!(t.unmap(13, 19), Ok(0));
        assert_eq!(t.unmap(0, 0), Ok(0));
    }

    #[test]
    fn a_full_table_refuses_and_stays_as_it_was() {
        let mut t = Table::new();
        for i in 0..MAX_LIVE_RUNS as u64 {
            t.insert(run(i * 4, 0, 3), 1, i + 1).unwrap();
        }
        assert_eq!(t.insert(run(1 << 30, 0, 1), 1, 9), Err(TableError::Full));
        let before = live(&t);
        assert_eq!(t.unmap(1, 1), Err(TableError::Full));
        assert_eq!(live(&t), before);
        // An edge needs no room.
        assert_eq!(t.unmap(0, 1), Ok(1));
    }

    #[test]
    fn a_host_mapping_is_kept_released_or_split() {
        let whole = run(10, 0, 10);
        let mut t = Table::new();
        t.insert(whole, 1, 1).unwrap();
        assert_eq!(t.fate(1, whole), Fate::Keep);
        assert_eq!(t.fate(2, whole), Fate::Release);
        t.unmap(14, 2).unwrap();
        assert_eq!(t.fate(1, whole), Fate::Split);
        // Another allocation takes the freed pages: not a piece of mapping 1.
        t.insert(run(14, 0, 2), 2, 2).unwrap();
        assert_eq!(t.fate(1, whole), Fate::Split);
        t.unmap(10, 4).unwrap();
        t.unmap(16, 4).unwrap();
        assert_eq!(t.fate(1, whole), Fate::Release);
        assert_eq!(t.fate(2, run(14, 0, 2)), Fate::Keep);
    }

    #[test]
    fn pieces_are_backed_again_one_by_one() {
        let whole = run(10, 0, 10);
        let mut t = Table::new();
        t.insert(whole, 1, 1).unwrap();
        t.insert(run(20, 0, 1), 2, 2).unwrap();
        t.unmap(14, 2).unwrap();
        assert_eq!(t.unbacked_len(), 0);
        assert_eq!(t.orphan(1, whole), 2);
        assert_eq!(t.unbacked_len(), 2);
        assert_eq!(t.fate(1, whole), Fate::Release);
        let first = t.unbacked(0).unwrap();
        assert_eq!((first.run, first.owner), (run(10, 0, 4), 1));
        assert!(t.back(first.run, 7));
        assert!(!t.back(first.run, 8));
        // The second could not be mapped: it stays, and is found again.
        let second = t.unbacked(first.run.aperture_page + 1).unwrap();
        assert_eq!(second.run, run(16, 6, 4));
        assert_eq!(t.unbacked(17), None);
        assert_eq!(t.unbacked(0), Some(second));
        assert_eq!(t.fate(7, first.run), Fate::Keep);
        assert_eq!(live(&t)[2], (20, 0, 1, 2, 2));
    }

    #[test]
    fn destroy_takes_every_run_of_the_owner() {
        let mut t = Table::new();
        for i in 0..6u64 {
            t.insert(run(i * 2, i, 1), (i % 2) as u32, i + 1).unwrap();
        }
        assert!(t.owns_any(1));
        t.drop_owner(1);
        assert!(!t.owns_any(1));
        assert_eq!(live(&t).iter().map(|l| l.4).collect::<Vec<_>>(), [1, 3, 5]);
        assert!(!t.is_empty() && Table::default().is_empty());
    }

    /// Random maps and unmaps against a page-by-page model.
    #[test]
    fn matches_a_page_model() {
        const PAGES: u64 = 64;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut t = Table::new();
        // Aperture page -> (memory page, owner, key).
        let mut model: BTreeMap<u64, (u64, u32, u64)> = BTreeMap::new();
        for key in 1..20_000u64 {
            let at = next(PAGES);
            let pages = 1 + next(12);
            if next(2) == 0 {
                let r = run(at, next(1000), pages);
                let owner = next(4) as u32;
                let free = (at..at + pages).all(|p| !model.contains_key(&p));
                assert_eq!(t.insert(r, owner, key).is_ok(), free);
                if free {
                    for i in 0..pages {
                        model.insert(at + i, (r.memory_page + i, owner, key));
                    }
                }
            } else {
                let mut removed = 0;
                for p in at..at + pages {
                    removed += u64::from(model.remove(&p).is_some());
                }
                assert_eq!(t.unmap(at, pages), Ok(removed));
            }
            let mut flat = BTreeMap::new();
            let mut last_end = 0;
            for l in &t.live {
                assert!(l.run.pages != 0 && l.run.aperture_page >= last_end);
                last_end = l.run.aperture_end();
                for i in 0..l.run.pages {
                    flat.insert(
                        l.run.aperture_page + i,
                        (l.run.memory_page + i, l.owner, l.key),
                    );
                }
            }
            assert_eq!(flat, model);
        }
    }
}
