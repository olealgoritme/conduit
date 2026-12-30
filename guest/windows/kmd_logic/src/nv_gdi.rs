//! `NvGdi`: with the NVIDIA personality, the GDI surfaces Windows never maps for the CPU
//! (`D3DKMDT_GDISURFACE_TEXTURE`: a window's redirection surface; `D3DKMDT_GDISURFACE_STAGING`)
//! are native video memory described by NVIDIA's own allocation record, and the GDI commands and
//! the windowed Presents into them run on the paging copy channel.
//!
//! # The record
//!
//! `DxgkDdiGetStandardAllocationDriverData` of the 610.74 KMD answers 586 bytes per allocation and
//! no resource data; [`record`] writes the same bytes, and [`writeback`] the fields its
//! CreateAllocation adds, which every opener (DWM's user-mode driver) reads. The test vectors
//! below are captured records. Inferred, not captured: the format code of `X8R8G8B8` surfaces, and
//! the rule behind the block height ([`block_height_log2`] fits every captured height). The block
//! height is in the record, so an opener follows ours whatever NVIDIA's rule is.
//!
//! # The copies
//!
//! [`push`] writes up to [`RECTS_PER_PUSH`] rectangles, copied between two [`Plane`]s or filled in
//! one, pitch-linear or block-linear on either side, 32 bits per pixel.

use crate::ce_present::{self as cp, Gen, Push, PushError, Remap, SurfaceLayout};
use crate::native_blt::Side;
use crate::native_memory::{self as nm, D3dSurface};

/// `NvGdi` (REG_DWORD): 0 = off (the default), 1 = on, 2 = on, and GDI commands may also name the
/// user-mode driver's own surfaces ([`drawn_as`]). With 2 the desktop stopped when Settings opened: a
/// GDI submission was never reported complete, cause open. Read once, NVIDIA personality only.
pub const KNOB: &str = "NvGdi";
pub const KNOB_DEFAULT: u32 = 0;

/// Whether the feature runs.
pub const fn on(nvidia: bool, knob: u32) -> bool {
    nvidia && (knob == 1 || knob == KNOB_ALL_SURFACES)
}

/// The knob value that also draws on surfaces the KMD did not describe.
pub const KNOB_ALL_SURFACES: u32 = 2;

/// The counters `kmd_render/src/ddi/nv_gdi.rs` writes.
pub const COUNTERS: &[&str] = &[
    "NvGdiOn", "NvGdiTex", "NvGdiStg", "NvGdiOther", "NvGdiOtherF", "NvGdiCopy", "NvGdiFill", "NvGdiRects",
    "NvGdiCpu", "NvGdiCeFail", "NvGdiCeWhy", "NvGdiRd", "NvGdiWr", "NvGdiBncFail", "NvGdiPres", "NvGdiPrFail",
    "NvGdiPrWhy", "NvGdiMaps", "NvGdiUs", "NvGdiMaxUs", "NvGdiD3d", "NvGdiD3dNo",
];

// ── the record ───────────────────────────────────────────────────────────────────────────────

/// `AllocationPrivateDriverDataSize`; `ResourcePrivateDriverDataSize` is 0.
pub const RECORD_BYTES: usize = 586;

/// `D3DKMDT_GDISURFACETYPE`.
pub const TEXTURE: u32 = 1;
pub const STAGING: u32 = 3;

const D3DDDIFMT_A8R8G8B8: u32 = 21;
const D3DDDIFMT_X8R8G8B8: u32 = 22;
const PIXEL_BYTES: u32 = 4;
const GOB_BYTES: u32 = 64;
const GOB_ROWS: u32 = 8;
/// The widest and highest surface a record can name (D3D's limit).
const MAX_EXTENT: u32 = 16384;

/// The record's format code of a `D3DDDIFORMAT`.
const fn format_code(d3dddi: u32) -> Option<u32> {
    match d3dddi {
        D3DDDIFMT_A8R8G8B8 => Some(0x07),
        D3DDDIFMT_X8R8G8B8 => Some(0x09),
        _ => None,
    }
}

/// The `D3DDDIFORMAT` of a record's format code (0 = not one of ours).
#[cfg(test)]
const fn d3dddi_of(code: u32) -> u32 {
    match code {
        0x07 => D3DDDIFMT_A8R8G8B8,
        0x09 => D3DDDIFMT_X8R8G8B8,
        _ => 0,
    }
}

/// The `D3DDDIFORMAT` GDI draws a native surface as. Windows also names surfaces the user-mode
/// driver made itself (Settings, Edge): the same memory with the same record fields, so they take
/// the same copies. `Err`: what `NvGdiD3dNo` says, 1 << 16 system memory, 2 << 16 no 2D picture,
/// 3 << 16 | format code for a format GDI commands do not reach here.
pub const fn drawn_as(side: &Side) -> Result<u32, u32> {
    if side.system {
        return Err(1 << 16);
    }
    if side.surface.is_none() {
        return Err(2 << 16);
    }
    match side.format {
        // sRGB is how a view reads it; GDI writes the stored bytes.
        0x07 | 0x88 => Ok(D3DDDIFMT_A8R8G8B8),
        0x09 => Ok(D3DDDIFMT_X8R8G8B8),
        code => Err(3 << 16 | (code & 0xffff)),
    }
}

/// log2 of the block height in GOBs.
pub const fn block_height_log2(height: u32) -> u32 {
    if height >= 496 || height % 128 == 0 {
        4
    } else if height >= 200 || height % 64 == 0 {
        3
    } else if height > 16 {
        2
    } else if height > 8 {
        1
    } else {
        0
    }
}

const fn align(value: u32, to: u32) -> u32 {
    value.div_ceil(to) * to
}

/// The private data of a `width` x `height` GDI surface, `None` for one that is not made native
/// (another type or format): it stays the KMD's own standard allocation.
pub fn record(gdi_type: u32, width: u32, height: u32, d3dddi: u32) -> Option<[u8; RECORD_BYTES]> {
    if width == 0 || height == 0 || width > MAX_EXTENT || height > MAX_EXTENT {
        return None;
    }
    let code = format_code(d3dddi)?;
    let (usage, flags) = match gdi_type {
        TEXTURE => (0x808, 0x8000_8011),
        STAGING => (0x800, 0x8000_0010),
        _ => return None,
    };
    let row = width * PIXEL_BYTES;
    let log2 = block_height_log2(height);
    let pitch_gobs = row.div_ceil(GOB_BYTES);
    let block_rows = GOB_ROWS << log2;
    let blocks_y = height.div_ceil(block_rows);
    let size = pitch_gobs * GOB_BYTES * blocks_y * block_rows;
    let (units, rest) = (size >> 16, ((size & 0xffff) >> 8) << 24);
    let fields = [
        (0x00, 0x4e56_4441),
        (0x04, 0x0001_0004),
        (0x08, RECORD_BYTES as u32),
        (0x0c, NVKM),
        (0x10, usage),
        (0x14, 0x0100_0000),
        (0x20, flags),
        (0x24, 3),
        (0x28, code),
        (0x30, width),
        (0x34, height),
        (0x38, 1),
        (0x3c, 1),
        (0x40, 1),
        (0x68, height << 16),
        (0x6c, PIXEL_BYTES << 16),
        (0x70, 0x0003_0000),
        (0x74, 0x0003_0000),
        (0x78, 0x0001_0000),
        (0x8c, 0x7810),
        (0x10c, align(row, 128) << 16),
        (0x110, rest),
        (0x114, units),
        (0x11c, PIXEL_BYTES << 16),
        (0x120, 0x0008_0002),
        (0x128, log2 << 16),
        (0x130, pitch_gobs << 16),
        (0x134, blocks_y << 16),
        (0x138, 0x0001_0000),
        (0x144, rest),
        (0x148, units),
        (MARK_AT, MARK_GDI),
    ];
    let mut out = [0; RECORD_BYTES];
    for (at, value) in fields {
        out.get_mut(at..at + 4)?.copy_from_slice(&u32::to_le_bytes(value));
    }
    Some(out)
}

const NVKM: u32 = 0x4e56_4b4d;
const MARK_AT: usize = 0x1e4;
const MARK_GDI: u32 = 0x4_0000;
/// `+0x20` of a TEXTURE.
const FLAG_TEXTURE: u32 = 1;

fn get(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..at + 4)
        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether a record is one [`record`] wrote (a user-mode driver's own never has the mark).
pub fn is_record(bytes: &[u8]) -> bool {
    bytes.len() >= RECORD_BYTES
        && get(bytes, 0x0c) == NVKM
        && get(bytes, MARK_AT) == MARK_GDI
        && get(bytes, 0x10) & 0x800 != 0
}

/// The fields CreateAllocation adds to `record`; `id` is the allocation's.
pub fn writeback(record: &[u8], id: u32) -> Option<[(usize, u32); nm::D3D_WRITEBACK_FIELDS]> {
    if !is_record(record) {
        return None;
    }
    let pitch = (get(record, 0x130) >> 16) * GOB_BYTES;
    let height = get(record, 0x34);
    let size = u64::from(get(record, 0x114)) << 16 | u64::from(get(record, 0x110) >> 24) << 8;
    let units = u32::try_from(size.div_ceil(nm::ALLOCATION_UNIT)).ok()?;
    let huge = size >= 2 << 20;
    let own = if get(record, 0x20) & FLAG_TEXTURE != 0 {
        // A number per surface, the same in every open, never 0.
        (0x1bc, (id % 0xffff + 1) << 16)
    } else {
        (0xb8, 0x2_0000)
    };
    Some([
        (0x38, 1),
        (0x3c, 1),
        own,
        (0xc0, (pitch / PIXEL_BYTES) << 16 | 0x4000),
        (0xc4, height << 16),
        (0xc8, pitch << 16),
        (0xd0, units),
        (0xd4, 0xffff_0000),
        (0xd8, units.checked_sub(1)?),
        (0xdc, PIXEL_BYTES << 16),
        (0xe0, if huge { 0x182 } else { 0x102 }),
        (0xf4, 0xffff_0000),
        (0xf8, 0xffff_ffff),
        (0xfc, 0xffff),
        (0x108, 0x8_0000),
        (0x10c, pitch << 16 | if huge { 0x10 } else { 0 }),
        (0x1ac, 0x6_0000),
        (0x1b0, 0x6_0000),
    ])
}

// ── the copies ───────────────────────────────────────────────────────────────────────────────

/// A mapped 32-bit surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    /// Its first byte.
    pub va: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    /// Block-linear, with this log2 of the block height; `None` = pitch-linear.
    pub tiled: Option<u32>,
}

impl Plane {
    pub const fn of(va: u64, s: &D3dSurface) -> Self {
        Self {
            va,
            width: s.width,
            height: s.height,
            pitch: s.pitch,
            tiled: Some(s.log2_gobs_y),
        }
    }

    /// Where `at` is: the address the engine starts from, and the layout.
    fn side(&self, (x, y): (u32, u32), (w, h): (u32, u32)) -> Result<(u64, SurfaceLayout), PushError> {
        let fits = w != 0
            && h != 0
            && x.checked_add(w).is_some_and(|r| r <= self.width)
            && y.checked_add(h).is_some_and(|b| b <= self.height)
            && u64::from(self.width) * u64::from(PIXEL_BYTES) <= u64::from(self.pitch);
        if !fits {
            return Err(PushError::Shape);
        }
        Ok(match self.tiled {
            None => (
                self.va + u64::from(y) * u64::from(self.pitch) + u64::from(x) * u64::from(PIXEL_BYTES),
                SurfaceLayout::Pitch,
            ),
            Some(log2) => (
                self.va,
                SurfaceLayout::BlockLinear {
                    block_height_log2: log2,
                    element_bytes: PIXEL_BYTES,
                    image_height: self.height,
                    origin_x_bytes: x * PIXEL_BYTES,
                    origin_y: y,
                },
            ),
        })
    }
}

/// One rectangle, in pixels (`from` unused by a fill).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Move {
    pub from: (u32, u32),
    pub to: (u32, u32),
    pub size: (u32, u32),
}

/// What happens to the rectangles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    Copy(Plane, Remap),
    /// Every pixel becomes this value.
    Fill(u32),
}

/// Rectangles of one push slot.
pub const RECTS_PER_PUSH: usize = 3;
/// `SET_OBJECT` 2, per rectangle at most 4 + 9 + 2 x 9 + 2, the release 6.
pub const PUSH_MAX_DWORDS: usize = 2 + RECTS_PER_PUSH * 33 + 6;
const _: () = assert!(PUSH_MAX_DWORDS as u64 * 4 <= crate::pg_gpu::ring::PUSH_SLOT_BYTES);

/// The bytes `moves` write (the engine's time budget).
pub fn bytes_of(moves: &[Move]) -> u64 {
    moves
        .iter()
        .map(|m| u64::from(m.size.0) * u64::from(m.size.1) * u64::from(PIXEL_BYTES))
        .sum()
}

/// One push: `moves` (at most [`RECTS_PER_PUSH`], in order) into `to`, then the release of `seq`.
#[allow(clippy::too_many_arguments)]
pub fn push(
    p: &mut Push<'_>,
    gen: Gen,
    first: bool,
    work: Work,
    to: &Plane,
    moves: &[Move],
    semaphore_va: u64,
    seq: u64,
) -> Result<(), PushError> {
    if moves.is_empty() || moves.len() > RECTS_PER_PUSH {
        return Err(PushError::Shape);
    }
    if first {
        cp::set_object(p, gen)?;
    }
    for m in moves {
        let (dst_va, dst_layout) = to.side(m.to, m.size)?;
        match work {
            Work::Copy(from, remap) => {
                let (src_va, layout) = from.side(m.from, m.size)?;
                cp::copy(
                    p,
                    gen,
                    &cp::CopyRect {
                        src_va,
                        dst_va,
                        src_pitch: from.pitch,
                        dst_pitch: to.pitch,
                        line_bytes: m.size.0 * PIXEL_BYTES,
                        lines: m.size.1,
                        layout,
                        dst_layout,
                        remap,
                        stamp: None,
                    },
                )?;
            }
            Work::Fill(color) => cp::fill_u32(p, gen, dst_va, to.pitch, m.size, dst_layout, color)?,
        }
    }
    crate::pg_gpu::release(p, semaphore_va, seq)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::native_blt::{self as nb, Request, Side};
    use std::vec::Vec;

    /// A captured record: `offset:value`, all other dwords 0.
    fn captured(text: &str) -> Vec<u8> {
        let mut out = std::vec![0u8; RECORD_BYTES];
        for field in text.split_whitespace() {
            let (at, value) = field.split_once(':').unwrap();
            let at = usize::from_str_radix(at, 16).unwrap();
            let value = u32::from_str_radix(value, 16).unwrap();
            out[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    const STAGING_1024X64: &str = "0:4e564441 4:10004 8:24a c:4e564b4d 10:800 14:1000000 20:80000010 24:3 28:7 30:400 \
        34:40 38:1 3c:1 40:1 68:400000 6c:40000 70:30000 74:30000 78:10000 8c:7810 10c:10000000 114:4 11c:40000 \
        120:80002 128:30000 130:400000 134:10000 138:10000 148:4 1e4:40000";
    const TEXTURE_993X519: &str = "0:4e564441 4:10004 8:24a c:4e564b4d 10:808 14:1000000 20:80008011 24:3 28:7 30:3e1 \
        34:207 38:1 3c:1 40:1 68:2070000 6c:40000 70:30000 74:30000 78:10000 8c:7810 10c:10000000 110:60000000 114:27 \
        11c:40000 120:80002 128:40000 130:3f0000 134:50000 138:10000 144:60000000 148:27 1e4:40000";

    #[test]
    fn surfaces_of_the_3d_driver_are_drawn_by_their_format() {
        let surface = Some(D3dSurface { width: 64, height: 64, log2_gobs_y: 3, pitch: 256 });
        let side = |format, system, surface| Side { surface, size: 1 << 16, system, format };
        assert_eq!(drawn_as(&side(0x07, false, surface)), Ok(D3DDDIFMT_A8R8G8B8));
        assert_eq!(drawn_as(&side(0x88, false, surface)), Ok(D3DDDIFMT_A8R8G8B8));
        assert_eq!(drawn_as(&side(0x09, false, surface)), Ok(D3DDDIFMT_X8R8G8B8));
        // Channel order or pixel size differ: not GDI's.
        for code in [0x20, 0x29, 0x36, 0] {
            assert_eq!(drawn_as(&side(code, false, surface)), Err(3 << 16 | code));
        }
        assert_eq!(drawn_as(&side(0x07, true, surface)), Err(1 << 16));
        assert_eq!(drawn_as(&side(0x07, false, None)), Err(2 << 16));
    }

    #[test]
    fn the_records_are_the_captured_ones() {
        assert_eq!(record(STAGING, 1024, 64, 21).unwrap()[..], captured(STAGING_1024X64)[..]);
        assert_eq!(record(TEXTURE, 993, 519, 21).unwrap()[..], captured(TEXTURE_993X519)[..]);
    }

    /// (type, width, height), then 0x10c 0x110 0x114 0x128 0x130 0x134 of captured records.
    const LAYOUTS: [((u32, u32, u32), [u32; 6]); 11] = [
        ((1, 656, 519), [0x0a80_0000, 0xa000_0000, 0x19, 0x4_0000, 0x29_0000, 0x5_0000]),
        ((1, 5120, 1440), [0x5000_0000, 0, 0x1e0, 0x4_0000, 0x140_0000, 0xc_0000]),
        ((1, 5120, 48), [0x5000_0000, 0, 0x14, 0x2_0000, 0x140_0000, 0x2_0000]),
        ((1, 1024, 768), [0x1000_0000, 0, 0x30, 0x4_0000, 0x40_0000, 0x6_0000]),
        ((1, 1024, 720), [0x1000_0000, 0, 0x30, 0x4_0000, 0x40_0000, 0x6_0000]),
        ((1, 1024, 48), [0x1000_0000, 0, 0x4, 0x2_0000, 0x40_0000, 0x2_0000]),
        ((1, 640, 480), [0x0a00_0000, 0, 0x14, 0x3_0000, 0x28_0000, 0x8_0000]),
        ((1, 640, 48), [0x0a00_0000, 0x8000_0000, 0x2, 0x2_0000, 0x28_0000, 0x2_0000]),
        ((3, 640, 64), [0x0a00_0000, 0x8000_0000, 0x2, 0x3_0000, 0x28_0000, 0x1_0000]),
        ((3, 5120, 64), [0x5000_0000, 0, 0x14, 0x3_0000, 0x140_0000, 0x1_0000]),
        ((3, 1024, 64), [0x1000_0000, 0, 0x4, 0x3_0000, 0x40_0000, 0x1_0000]),
    ];

    #[test]
    fn the_layouts_are_the_captured_ones() {
        for ((kind, w, h), want) in LAYOUTS {
            let r = record(kind, w, h, 21).unwrap();
            let got = [0x10c, 0x110, 0x114, 0x128, 0x130, 0x134].map(|at| get(&r, at));
            assert_eq!(got, want, "{w}x{h}");
            assert_eq!([get(&r, 0x144), get(&r, 0x148)], [want[1], want[2]]);
        }
        for (h, log2) in [(1, 0), (8, 0), (16, 1), (48, 2), (64, 3), (192, 3), (224, 3), (256, 4), (480, 3), (519, 4)] {
            assert_eq!(block_height_log2(h), log2, "{h}");
        }
    }

    #[test]
    fn other_surfaces_keep_the_standard_path() {
        for (kind, w, h, format) in [(2, 64, 64, 21), (4, 64, 64, 28), (1, 64, 64, 28), (1, 0, 64, 21), (1, 64, 20000, 21)] {
            assert!(record(kind, w, h, format).is_none());
        }
        assert!(!on(false, 1) && !on(true, 0) && on(true, 1) && on(true, 2) && !on(true, 3));
        assert_eq!(KNOB_DEFAULT, 0);
    }

    fn after_create(kind: u32, w: u32, h: u32) -> Vec<u8> {
        let mut r = record(kind, w, h, 21).unwrap().to_vec();
        let fields = writeback(&r, 6).unwrap();
        nm::apply_fields(&mut r, &fields).unwrap();
        r
    }

    #[test]
    fn create_adds_the_captured_fields() {
        // 0xc0 0xc4 0xc8 0xd0 0xd8 0xe0 0x10c
        let cases = [
            ((1, 993, 519), [0x03f0_4000, 0x0207_0000, 0x0fc0_0000, 0x28, 0x27, 0x182, 0x0fc0_0010]),
            ((1, 656, 519), [0x0290_4000, 0x0207_0000, 0x0a40_0000, 0x1a, 0x19, 0x102, 0x0a40_0000]),
            ((1, 640, 48), [0x0280_4000, 0x0030_0000, 0x0a00_0000, 0x3, 0x2, 0x102, 0x0a00_0000]),
            ((1, 1024, 768), [0x0400_4000, 0x0300_0000, 0x1000_0000, 0x30, 0x2f, 0x182, 0x1000_0010]),
            ((3, 1024, 64), [0x0400_4000, 0x0040_0000, 0x1000_0000, 0x4, 0x3, 0x102, 0x1000_0000]),
        ];
        for ((kind, w, h), want) in cases {
            let r = after_create(kind, w, h);
            let got = [0xc0, 0xc4, 0xc8, 0xd0, 0xd8, 0xe0, 0x10c].map(|at| get(&r, at));
            assert_eq!(got, want, "{w}x{h}");
            let (texture, staging) = (get(&r, 0x1bc), get(&r, 0xb8));
            assert_eq!((texture != 0, staging), if kind == TEXTURE { (true, 0) } else { (false, 0x2_0000) });
            // Applied again at every open, to a record that has the fields already.
            let mut again = r.clone();
            nm::apply_fields(&mut again, &writeback(&r, 6).unwrap()).unwrap();
            assert_eq!(again, r);
        }
        assert_eq!(writeback(&after_create(TEXTURE, 64, 64), 0xffff).unwrap()[2], (0x1bc, 0x1_0000));
        assert!(writeback(&[0; RECORD_BYTES], 1).is_none());
    }

    /// The native-memory code takes the record as it takes a user-mode driver's.
    #[test]
    fn the_native_path_reads_the_record() {
        for (kind, w, h) in [(TEXTURE, 993, 519), (STAGING, 640, 64), (TEXTURE, 5120, 1440)] {
            let r = record(kind, w, h, 21).unwrap();
            let parsed = nm::parse_allocation_private(&r).unwrap();
            let s = nm::d3d_surface(&r).unwrap();
            assert_eq!((s.width, s.height, s.log2_gobs_y), (w, h, block_height_log2(h)));
            assert_eq!(s.pitch, (w * 4).div_ceil(64) * 64);
            assert!(nm::d3d_surface_bytes(&s) <= parsed.size);
            assert!(crate::native_perf::is_gpu_only_record(&r) && !parsed.system_backed());
            assert_eq!(crate::native_perf::requested_compression(&r, false), 0);
            assert_eq!(d3dddi_of(nm::d3d_format(&r)), 21);
        }
        assert_eq!(d3dddi_of(get(&record(TEXTURE, 64, 64, 22).unwrap(), 0x28)), 22);
    }

    fn words(n: usize, f: impl FnOnce(&mut Push<'_>) -> Result<(), PushError>) -> Result<Vec<u32>, PushError> {
        let mut buf = std::vec![0u32; n];
        let mut p = Push::new(&mut buf);
        f(&mut p)?;
        Ok(p.words().to_vec())
    }

    const TILED: Plane = Plane { va: 0x60_0000_0000, width: 1600, height: 900, pitch: 6400, tiled: Some(4) };
    const LINEAR: Plane = Plane { va: 0x68_0000_0000, width: 1600, height: 900, pitch: 6656, tiled: None };

    fn one(work: Work, to: &Plane, moves: &[Move], first: bool) -> Result<Vec<u32>, PushError> {
        words(PUSH_MAX_DWORDS, |p| push(p, Gen::Gb202, first, work, to, moves, 0x1000, 7))
    }

    #[test]
    fn the_largest_push_fits_its_slot() {
        let m = Move { from: (1, 2), to: (3, 4), size: (5, 6) };
        let opaque = Remap::Select(cp::Selector::SWAP_RB.with_alpha_one());
        let full = one(Work::Copy(TILED, opaque), &TILED, &[m; RECTS_PER_PUSH], true).unwrap();
        assert_eq!(full.len(), PUSH_MAX_DWORDS);
        assert!(one(Work::Fill(1), &TILED, &[m; RECTS_PER_PUSH], true).is_ok());
        assert!(one(Work::Fill(1), &TILED, &[m; RECTS_PER_PUSH + 1], true).is_err());
        assert!(one(Work::Fill(1), &TILED, &[], true).is_err());
    }

    #[test]
    fn a_linear_side_starts_at_its_rectangle_and_a_tiled_one_at_its_origin() {
        let m = Move { from: (8, 2), to: (3, 4), size: (5, 6) };
        let push = one(Work::Copy(LINEAR, Remap::None), &TILED, &[m], false).unwrap();
        let from = LINEAR.va + 2 * 6656 + 8 * 4;
        assert_eq!(push[1..9], [0x68, from as u32, 0x60, 0, 6656, 6400, 20, 6]);
        // The destination's block state (bytes, no remap), then its origin.
        assert_eq!(push[11..15], [6400, 900, 1, 0]);
        assert_eq!(push[16..18], [12, 4]);
        let launch = push[19];
        assert_ne!(launch & cp::LAUNCH_SRC_PITCH, 0);
        assert_eq!(launch & cp::LAUNCH_DST_PITCH, 0);
    }

    #[test]
    fn a_fill_counts_in_pixels() {
        let m = Move { from: (0, 0), to: (3, 4), size: (5, 6) };
        let push = one(Work::Fill(0xff11_2233), &LINEAR, &[m], false).unwrap();
        let at = LINEAR.va + 4 * 6656 + 3 * 4;
        assert_eq!(push[1..3], [0xff11_2233, crate::pg_gpu::REMAP_FILL_U32]);
        assert_eq!(push[4..12], [0x68, at as u32, 0x68, at as u32, 6656, 6656, 5, 6]);
        assert_ne!(push[13] & cp::LAUNCH_REMAP_ENABLE, 0);
        let push = one(Work::Fill(1), &TILED, &[m], false).unwrap();
        assert_eq!(push[14..18], [1600, 900, 1, 0]);
        assert_eq!(push[19..21], [3, 4]);
        assert_eq!(push[22] & cp::LAUNCH_DST_PITCH, 0);
    }

    #[test]
    fn a_rectangle_outside_its_surface_is_refused() {
        for m in [
            Move { from: (0, 0), to: (1596, 0), size: (5, 6) },
            Move { from: (0, 895), to: (0, 0), size: (5, 6) },
            Move { from: (0, 0), to: (0, 0), size: (0, 6) },
            Move { from: (u32::MAX, 0), to: (0, 0), size: (5, 6) },
        ] {
            assert!(one(Work::Copy(LINEAR, Remap::None), &TILED, &[m], false).is_err());
        }
        assert_eq!(bytes_of(&[Move { size: (5, 6), ..Move::default() }; 2]), 240);
    }

    #[test]
    fn a_present_into_a_window_surface() {
        let side = |w, h, format| {
            let r = record(TEXTURE, w, h, format).unwrap();
            let size = nm::parse_allocation_private(&r).unwrap().size;
            Side { surface: nm::d3d_surface(&r), size, system: false, format: nm::d3d_format(&r) }
        };
        let rect = |l, t, r, b| nb::Rect { left: l, top: t, right: r, bottom: b };
        let request = Request {
            flags: 1,
            multipass: 0,
            source: rect(0, 0, 1600, 900),
            destination: rect(8, 31, 1608, 931),
            sub_rects: &[],
        };
        let (app, window) = (side(1600, 900, 22), side(1616, 939, 21));
        let (bytes, copy) = nb::tiled_copy(&request, (1, 2), &app, &window, 256 << 20).unwrap();
        assert_eq!(bytes, nm::d3d_surface_bytes(&window.surface.unwrap()));
        assert_eq!((copy.count, copy.pitch), (1, 6464));
        assert_eq!(copy.parts[0].destination, (8, 31));
        // X8 into A8 writes an opaque alpha.
        assert_ne!(copy.remap, Remap::None);
        let refused = |ids, a: &Side, b: &Side| nb::tiled_copy(&request, ids, a, b, 256 << 20).unwrap_err();
        assert_eq!(refused((2, 2), &app, &window), nb::Why::Same);
        assert_eq!(refused((1, 2), &app, &Side { system: true, ..window }), nb::Why::System);
        assert_eq!(refused((1, 2), &app, &Side { format: 0, ..window }), nb::Why::Destination);
        assert_eq!(refused((1, 2), &app, &Side { size: 4096, ..window }), nb::Why::Size);
        assert_eq!(refused((1, 2), &window, &app), nb::Why::Part);
    }

    #[test]
    fn the_counters_are_listed_and_fit_a_value_name() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../kmd_render/src/ddi/nv_gdi.rs");
        let Ok(source) = std::fs::read_to_string(path) else {
            return;
        };
        let written: Vec<&str> = source
            .split("rec(b\"")
            .skip(1)
            .filter_map(|s| s.split('"').next())
            .collect();
        assert_eq!(written, COUNTERS);
        assert!(COUNTERS.iter().all(|n| n.len() <= 14));
        assert!(source.contains(&std::format!("KnobName::new(b\"{KNOB}\")")));
    }
}
