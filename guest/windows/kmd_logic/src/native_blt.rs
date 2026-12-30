//! Blt Presents between NVIDIA (native) surfaces.
//!
//! # The allocation array
//!
//! A context created with `DXGK_CREATECONTEXTFLAGS.VirtualAddressing` gets
//! `DXGKARG_PRESENT.pAllocationInfo`: three `DXGK_PRESENTALLOCATIONINFO` of 32 bytes, not the
//! 24-byte `DXGK_ALLOCATIONLIST` of the other contexts (dxgkrnl 26100.9711,
//! `DXGCONTEXT::SubmitPresentWithDmaBuffer`). Read as the latter, both handles are null.
//!
//! # The copy
//!
//! [`whole_copy`] accepts only what is right without knowing how the user-mode driver lays a
//! surface out: every byte of one surface into another of the same description. The records name
//! no format and no bytes per pixel, so a part of a surface, a scaled or a converted copy is
//! refused with its [`Why`].
//!
//! [`window_copy`] is the windowed Present into a surface of Windows' own (pitch-linear, in system
//! pages): the rectangles Windows names, unscaled, 32-bit formats only.
//!
//! # The order
//!
//! The copy runs when the queue's work submitted before the Present is done
//! (`present_fence::Pending`), and the submissions after the Present stay off the channel until
//! it is over ([`Holds`]): the application may draw into the source again at once.
//!
//! A copy travels from `DxgkDdiPresent` (which knows the surfaces) over
//! `DxgkDdiSignalMonitoredFence` (which knows the queue and the fence value; same thread, next
//! call) to `DxgkDdiSubmitCommandToHwQueue` (its turn) in [`Table`].

use crate::ce_present::{self as cp, Remap};
use crate::native_memory::{d3d_surface_bytes, D3dSurface};

/// `NvBltCopy` (REG_DWORD): 1 = copy, 0 = only classify and count. `NvBltCopyOn` = in force.
pub const DEFAULT_KNOB: u32 = 1;

/// `DXGK_CREATECONTEXTFLAGS.VirtualAddressing`.
pub const CONTEXT_VIRTUAL_ADDRESSING: u32 = 1 << 2;

pub const INFO_BYTES: usize = 32;
/// `DXGK_PRESENT_MAX_INDEX + 1` entries.
pub const INFOS_BYTES: usize = 3 * INFO_BYTES;
const SOURCE_INDEX: usize = 1;
const DESTINATION_INDEX: usize = 2;

/// The source and destination `hDeviceSpecificAllocation` of a `DXGK_PRESENTALLOCATIONINFO`
/// array (0 = none).
pub fn info_handles(bytes: &[u8; INFOS_BYTES]) -> (u64, u64) {
    let handle = |index: usize| {
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[index * INFO_BYTES..index * INFO_BYTES + 8]);
        u64::from_le_bytes(word)
    };
    (handle(SOURCE_INDEX), handle(DESTINATION_INDEX))
}

/// What the two sides of a Blt are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Class {
    /// A side has no handle (a colour fill has no source).
    NoHandle = 0,
    BothNative = 1,
    /// Native source, destination of the KMD's own kind (dxgkrnl's standard allocations).
    ToHelios = 2,
    FromHelios = 3,
    Neither = 4,
}

pub const CLASSES: usize = 5;

/// `handles` as [`info_handles`] gives them, `ids` the native ids behind them (0 = not native).
pub const fn classify(handles: (u64, u64), ids: (u32, u32)) -> Class {
    if handles.0 == 0 || handles.1 == 0 {
        return Class::NoHandle;
    }
    match (ids.0 != 0, ids.1 != 0) {
        (true, true) => Class::BothNative,
        (true, false) => Class::ToHelios,
        (false, true) => Class::FromHelios,
        (false, false) => Class::Neither,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    fn is_whole(&self, s: &D3dSurface) -> bool {
        self.left == 0
            && self.top == 0
            && u32::try_from(self.right) == Ok(s.width)
            && u32::try_from(self.bottom) == Ok(s.height)
    }
}

/// One side of a copy, from the native-memory state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Side {
    pub surface: Option<D3dSurface>,
    /// Bytes of the RM memory.
    pub size: u64,
    /// The bytes are VidMm's system pages, not video memory.
    pub system: bool,
    /// The record's pixel format (`native_memory::d3d_format`), 0 = unknown.
    pub format: u32,
}

/// What a Present asks for.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// `DXGK_PRESENTFLAGS`.
    pub flags: u32,
    pub multipass: u32,
    pub source: Rect,
    pub destination: Rect,
    /// `pDstSubRects`; empty = the whole destination rectangle.
    pub sub_rects: &'a [Rect],
}

const FLAG_BLT: u32 = 1;

/// Why nothing is copied (`NvBltWhy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Why {
    /// More than a plain Blt: fill, colour key, sRGB, rotation, stereo.
    Flags = 1,
    Multipass = 2,
    /// The source and the destination are one allocation.
    Same = 3,
    /// A side is in system memory.
    System = 4,
    /// A record describes no block-linear 2D surface.
    NoSurface = 5,
    /// The two descriptions or sizes differ.
    Layout = 6,
    /// The pitch does not fix the bytes per pixel, so equal descriptions may still differ.
    Pixel = 7,
    /// A rectangle is not the whole surface.
    Part = 8,
    /// The surface is larger than its memory, or than one mapping takes.
    Size = 9,
    /// The two rectangles differ in size.
    Scaled = 10,
    /// More sub-rectangles than one copy takes ([`PARTS`]).
    Parts = 11,
    /// The destination is no surface this copies into.
    Destination = 12,
}

/// The one power of two up to 16 bytes per pixel whose row, rounded up to 64 bytes, is the pitch.
fn pixel_bytes(s: &D3dSurface) -> Option<u32> {
    let mut fits = (0..5u32)
        .map(|n| 1u32 << n)
        .filter(|b| (u64::from(s.width) * u64::from(*b)).div_ceil(64) * 64 == u64::from(s.pitch));
    let one = fits.next()?;
    fits.next().is_none().then_some(one)
}

/// The bytes to copy, from the start of `source` to the start of `destination`.
/// `ids` are the native ids, `max` the most one mapping takes.
pub fn whole_copy(
    request: &Request<'_>,
    ids: (u32, u32),
    source: &Side,
    destination: &Side,
    max: u64,
) -> Result<u64, Why> {
    if request.flags != FLAG_BLT {
        return Err(Why::Flags);
    }
    if request.multipass != 0 {
        return Err(Why::Multipass);
    }
    if ids.0 == ids.1 {
        return Err(Why::Same);
    }
    if source.system || destination.system {
        return Err(Why::System);
    }
    let (Some(from), Some(to)) = (source.surface, destination.surface) else {
        return Err(Why::NoSurface);
    };
    if from != to || source.size != destination.size {
        return Err(Why::Layout);
    }
    if pixel_bytes(&from).is_none() {
        return Err(Why::Pixel);
    }
    let whole = request.sub_rects.is_empty() || request.sub_rects.iter().any(|r| r.is_whole(&to));
    if !request.source.is_whole(&from) || !request.destination.is_whole(&to) || !whole {
        return Err(Why::Part);
    }
    let bytes = d3d_surface_bytes(&from);
    if bytes == 0 || bytes > source.size || bytes > max {
        return Err(Why::Size);
    }
    Ok(bytes)
}

/// The present flags that ask for more than a copy: ColorFill, SrcColorKey, DstColorKey,
/// LinearToSrgb, Rotate, FlipStereo, FlipStereoTemporaryMono.
const FLAGS_MORE: u32 = 0x3f2;

/// Rectangles of one window copy: as many as one push slot holds (`pg_gpu::window_push`).
pub const PARTS: usize = 4;

/// One rectangle of a window copy, in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Part {
    pub source: (u32, u32),
    pub destination: (u32, u32),
    pub size: (u32, u32),
}

/// A pitch-linear 32-bit destination in system pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Linear {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub dxgi_format: u32,
}

/// The copy of a frame into a window's surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub surface: D3dSurface,
    pub pitch: u32,
    /// Bytes of the destination, from its first page.
    pub bytes: u64,
    pub remap: Remap,
    pub parts: [Part; PARTS],
    pub count: usize,
}

/// The `DXGI_FORMAT` of a D3D record's 32-bit colour format. The codes were read from the
/// 610.88 UMD's records of textures that differ in format only.
const fn dxgi(format: u32) -> Option<u32> {
    match format {
        0x07 => Some(87),
        0x88 => Some(91),
        0x09 => Some(88),
        0x20 => Some(28),
        0x59 => Some(29),
        _ => None,
    }
}

/// Its `DRM_FORMAT_*`.
const fn fourcc(format: u32) -> Option<u32> {
    match dxgi(format) {
        Some(format) => cp::dst_fourcc_for_dxgi(format),
        None => None,
    }
}

const PIXEL_BYTES: u32 = 4;

/// The rectangle `r` as (x, y, width, height), if it is not empty and inside `width` x `height`.
fn inside(r: &Rect, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let (l, t) = (u32::try_from(r.left).ok()?, u32::try_from(r.top).ok()?);
    let (right, bottom) = (u32::try_from(r.right).ok()?, u32::try_from(r.bottom).ok()?);
    (l < right && t < bottom && right <= width && bottom <= height)
        .then(|| (l, t, right - l, bottom - t))
}

/// The copy of a Present whose destination is a surface of Windows' own.
/// `max`: the most source bytes one mapping takes.
pub fn window_copy(
    request: &Request<'_>,
    source: &Side,
    destination: &Linear,
    max: u64,
) -> Result<(u64, Window), Why> {
    if request.flags & FLAG_BLT == 0 || request.flags & FLAGS_MORE != 0 {
        return Err(Why::Flags);
    }
    if request.multipass != 0 {
        return Err(Why::Multipass);
    }
    if source.system {
        return Err(Why::System);
    }
    let surface = source.surface.ok_or(Why::NoSurface)?;
    let from = fourcc(source.format).ok_or(Why::Pixel)?;
    let to = cp::dst_fourcc_for_dxgi(destination.dxgi_format).ok_or(Why::Destination)?;
    let remap = cp::remap_for(from, to).map_err(|_| Why::Pixel)?;
    let row = u64::from(destination.width) * u64::from(PIXEL_BYTES);
    if row > u64::from(destination.pitch) || destination.pitch % PIXEL_BYTES != 0 {
        return Err(Why::Destination);
    }
    if u64::from(surface.width) * u64::from(PIXEL_BYTES) > u64::from(surface.pitch) {
        return Err(Why::Pixel);
    }
    let bytes = d3d_surface_bytes(&surface);
    if bytes == 0 || bytes > source.size || bytes > max {
        return Err(Why::Size);
    }
    let s = inside(&request.source, surface.width, surface.height).ok_or(Why::Part)?;
    let d = inside(&request.destination, destination.width, destination.height).ok_or(Why::Part)?;
    if (s.2, s.3) != (d.2, d.3) {
        return Err(Why::Scaled);
    }
    let mut parts = [Part::default(); PARTS];
    let mut count = 0;
    let whole = [request.destination];
    let list = if request.sub_rects.is_empty() { &whole[..] } else { request.sub_rects };
    for r in list {
        // The part of it inside the destination rectangle.
        let to = &request.destination;
        let clipped = Rect {
            left: r.left.max(to.left),
            top: r.top.max(to.top),
            right: r.right.min(to.right),
            bottom: r.bottom.min(to.bottom),
        };
        let Some(c) = inside(&clipped, destination.width, destination.height) else {
            continue;
        };
        let slot = parts.get_mut(count).ok_or(Why::Parts)?;
        *slot = Part {
            source: (s.0 + (c.0 - d.0), s.1 + (c.1 - d.1)),
            destination: (c.0, c.1),
            size: (c.2, c.3),
        };
        count += 1;
    }
    if count == 0 {
        return Err(Why::Part);
    }
    let window = Window {
        surface,
        pitch: destination.pitch,
        bytes: u64::from(destination.pitch) * u64::from(destination.height),
        remap,
        parts,
        count,
    };
    Ok((bytes, window))
}

/// The copy of a Present into a native window surface (`nv_gdi`): the rectangles and rules of
/// [`window_copy`], the destination block-linear in video memory. Only for a surface whose memory
/// is not compressed: the copy engine writes it as plain memory.
pub fn tiled_copy(
    request: &Request<'_>,
    ids: (u32, u32),
    source: &Side,
    destination: &Side,
    max: u64,
) -> Result<(u64, Window), Why> {
    if ids.0 == ids.1 {
        return Err(Why::Same);
    }
    if destination.system {
        return Err(Why::System);
    }
    let to = destination.surface.ok_or(Why::Destination)?;
    let bytes = d3d_surface_bytes(&to);
    if bytes == 0 || bytes > destination.size || bytes > max {
        return Err(Why::Size);
    }
    let linear = Linear {
        width: to.width,
        height: to.height,
        pitch: to.pitch,
        dxgi_format: dxgi(destination.format).ok_or(Why::Destination)?,
    };
    let (_, mut window) = window_copy(request, source, &linear, max)?;
    window.bytes = bytes;
    Ok((bytes, window))
}

/// The GPFIFO positions a channel may not pass while Present copies are owed, oldest first.
/// `latest` is the GP_PUT of the last submission taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holds<const N: usize> {
    limits: [u32; N],
    len: usize,
}

impl<const N: usize> Holds<N> {
    pub const fn new() -> Self {
        Self {
            limits: [0; N],
            len: 0,
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Submissions after `latest` wait for one more copy. `false`: no room.
    pub fn push(&mut self, latest: u32) -> bool {
        if self.len == N {
            return false;
        }
        self.limits[self.len] = latest;
        self.len += 1;
        true
    }

    /// The GP_PUT the channel may see.
    pub fn visible(&self, latest: u32) -> u32 {
        if self.len == 0 {
            latest
        } else {
            self.limits[0]
        }
    }

    /// The oldest copy is over: the GP_PUT the channel may see now.
    pub fn pop(&mut self, latest: u32) -> u32 {
        if self.len != 0 {
            self.limits.copy_within(1..self.len, 0);
            self.len -= 1;
        }
        self.visible(latest)
    }
}

impl<const N: usize> Default for Holds<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// One copy: `bytes` from the start of native allocation `source` to that of `destination`; with
/// `window`, its rectangles into the pages of the KMD's resource `destination` instead, or, when
/// `tiled`, into native allocation `destination`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blit {
    pub source: u32,
    pub destination: u32,
    pub bytes: u64,
    pub window: Option<Window>,
    pub tiled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Free,
    /// From Present, by context.
    Stashed,
    /// The queue and fence value are known.
    Filed,
    /// Submitted; waits for the work before it.
    Taken,
    /// May run.
    Ready,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    step: Step,
    token: u32,
    /// Order within the step.
    order: u64,
    context: usize,
    queue: usize,
    value: u64,
    copy: Blit,
}

const FREE: Row = Row {
    step: Step::Free,
    token: 0,
    order: 0,
    context: 0,
    queue: 0,
    value: 0,
    copy: Blit {
        source: 0,
        destination: 0,
        bytes: 0,
        window: None,
        tiled: false,
    },
};

/// A copy to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Job {
    pub token: u32,
    pub queue: usize,
    pub copy: Blit,
}

/// The copies between their Present and their end. `context` and `queue` are identities.
pub struct Table<const N: usize> {
    rows: [Row; N],
    token: u32,
    order: u64,
}

impl<const N: usize> Table<N> {
    pub const fn new() -> Self {
        Self {
            rows: [FREE; N],
            token: 0,
            order: 0,
        }
    }

    fn next_order(&mut self) -> u64 {
        self.order += 1;
        self.order
    }

    fn free_where(&mut self, gone: impl Fn(&Row) -> bool) {
        for row in self.rows.iter_mut() {
            if row.step != Step::Free && gone(row) {
                *row = FREE;
            }
        }
    }

    /// A Present of `context` begins: what an earlier one left was never submitted.
    pub fn clear_stash(&mut self, context: usize) {
        self.free_where(|r| r.step == Step::Stashed && r.context == context);
    }

    /// Present's copy. With no room the oldest stash of another context goes; `false`: there is
    /// none.
    pub fn stash(&mut self, context: usize, copy: Blit) -> bool {
        self.clear_stash(context);
        let at = match self.rows.iter().position(|r| r.step == Step::Free) {
            Some(at) => at,
            None => {
                let oldest = (0..N)
                    .filter(|&i| self.rows[i].step == Step::Stashed)
                    .min_by_key(|&i| self.rows[i].order);
                match oldest {
                    Some(at) => at,
                    None => return false,
                }
            }
        };
        // Never 0.
        self.token = self.token.checked_add(1).unwrap_or(1);
        self.rows[at] = Row {
            step: Step::Stashed,
            token: self.token,
            order: self.next_order(),
            context,
            copy,
            ..FREE
        };
        true
    }

    /// The fence request after the Present: the copy belongs to the submission that writes
    /// `value` on `queue`.
    pub fn file(&mut self, context: usize, queue: usize, value: u64) -> bool {
        self.free_where(|r| r.step == Step::Filed && r.queue == queue && r.value == value);
        for row in self.rows.iter_mut() {
            if row.step == Step::Stashed && row.context == context {
                row.step = Step::Filed;
                row.queue = queue;
                row.value = value;
                return true;
            }
        }
        false
    }

    /// The submission of `value` on `queue`: its copy, if it has one. Copies filed for smaller
    /// values were never submitted.
    pub fn take(&mut self, queue: usize, value: u64) -> Option<u32> {
        self.free_where(|r| r.step == Step::Filed && r.queue == queue && r.value < value);
        let row = self
            .rows
            .iter_mut()
            .find(|r| r.step == Step::Filed && r.queue == queue && r.value == value)?;
        row.step = Step::Taken;
        Some(row.token)
    }

    /// The work before the copy is done.
    pub fn ready(&mut self, token: u32) -> bool {
        let order = self.next_order();
        match self
            .rows
            .iter_mut()
            .find(|r| r.step == Step::Taken && r.token == token)
        {
            Some(row) => {
                row.step = Step::Ready;
                row.order = order;
                true
            }
            None => false,
        }
    }

    /// The next copy to run, in the order they became ready.
    pub fn next_ready(&mut self) -> Option<Job> {
        let row = self
            .rows
            .iter_mut()
            .filter(|r| r.step == Step::Ready)
            .min_by_key(|r| r.order)?;
        row.step = Step::Running;
        Some(Job {
            token: row.token,
            queue: row.queue,
            copy: row.copy,
        })
    }

    pub fn done(&mut self, token: u32) {
        self.free_where(|r| r.token == token);
    }

    /// The queue is gone. A running copy keeps its row until [`Self::done`].
    pub fn forget_queue(&mut self, queue: usize) {
        self.free_where(|r| {
            r.queue == queue && !matches!(r.step, Step::Stashed | Step::Running)
        });
    }
}

impl<const N: usize> Default for Table<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// The counters `ddi/native_blt.rs` publishes (at most 14 characters).
pub const COUNTERS: [&str; 24] = [
    "NvBltCopyOn",
    "NvBltNoHandle",
    "NvBltNN",
    "NvBltNH",
    "NvBltHN",
    "NvBltHH",
    "NvBltWhy",
    "NvBltWhyN",
    "NvBltOk",
    "NvBltStash",
    "NvBltLost",
    "NvBltDone",
    "NvBltFail",
    "NvBltFailWhy",
    "NvBltUs",
    "NvBltMaxUs",
    "NvBltWin",
    "NvBltWinWhy",
    "NvBltWinWhyN",
    "NvBltWinFl",
    "NvBltWinFmt",
    "NvBltWinDst",
    "NvBltWinMap",
    "NvBltWinGpu",
];

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    const MAX: u64 = 256 << 20;
    const HD: D3dSurface = D3dSurface {
        width: 1600,
        height: 900,
        log2_gobs_y: 4,
        pitch: 6400,
    };
    const WHOLE: Rect = Rect {
        left: 0,
        top: 0,
        right: 1600,
        bottom: 900,
    };

    fn side(surface: D3dSurface) -> Side {
        Side {
            surface: Some(surface),
            size: 0x64_0000,
            system: false,
            format: 0x20,
        }
    }

    fn request() -> Request<'static> {
        Request {
            flags: 1,
            multipass: 0,
            source: WHOLE,
            destination: WHOLE,
            sub_rects: &[],
        }
    }

    #[test]
    fn handles_come_from_the_32_byte_entries() {
        let mut bytes = [0u8; INFOS_BYTES];
        bytes[0x20..0x28].copy_from_slice(&0xffff_a000_1111_0000u64.to_le_bytes());
        bytes[0x28..0x30].copy_from_slice(&0x1_0000u64.to_le_bytes());
        bytes[0x40..0x48].copy_from_slice(&0xffff_a000_2222_0000u64.to_le_bytes());
        assert_eq!(
            info_handles(&bytes),
            (0xffff_a000_1111_0000, 0xffff_a000_2222_0000)
        );
        assert_eq!(info_handles(&[0; INFOS_BYTES]), (0, 0));
    }

    #[test]
    fn classes() {
        assert_eq!(classify((0, 1), (0, 5)), Class::NoHandle);
        assert_eq!(classify((1, 2), (4, 5)), Class::BothNative);
        assert_eq!(classify((1, 2), (4, 0)), Class::ToHelios);
        assert_eq!(classify((1, 2), (0, 5)), Class::FromHelios);
        assert_eq!(classify((1, 2), (0, 0)), Class::Neither);
    }

    #[test]
    fn a_whole_surface_is_copied_to_its_last_block() {
        // 900 rows are 8 blocks of 128.
        let want = 6400 * 1024;
        assert_eq!(whole_copy(&request(), (1, 2), &side(HD), &side(HD), MAX), Ok(want));
        let part = Rect { right: 10, ..WHOLE };
        let subs = [part, WHOLE];
        let r = Request { sub_rects: &subs, ..request() };
        assert_eq!(whole_copy(&r, (1, 2), &side(HD), &side(HD), MAX), Ok(want));
    }

    #[test]
    fn everything_else_is_refused() {
        let go = |r: &Request<'_>, a: Side, b: Side| whole_copy(r, (1, 2), &a, &b, MAX);
        let s = side(HD);
        for bit in 1..32 {
            let r = Request { flags: 1 | 1 << bit, ..request() };
            assert_eq!(go(&r, s, s), Err(Why::Flags));
        }
        assert_eq!(go(&Request { flags: 0, ..request() }, s, s), Err(Why::Flags));
        assert_eq!(go(&Request { multipass: 1, ..request() }, s, s), Err(Why::Multipass));
        assert_eq!(whole_copy(&request(), (3, 3), &s, &s, MAX), Err(Why::Same));
        assert_eq!(go(&request(), Side { system: true, ..s }, s), Err(Why::System));
        assert_eq!(go(&request(), s, Side { system: true, ..s }), Err(Why::System));
        assert_eq!(go(&request(), s, Side { surface: None, ..s }), Err(Why::NoSurface));
        for other in [
            D3dSurface { width: 1599, ..HD },
            D3dSurface { height: 899, ..HD },
            D3dSurface { log2_gobs_y: 3, ..HD },
            D3dSurface { pitch: 6464, ..HD },
        ] {
            assert_eq!(go(&request(), s, side(other)), Err(Why::Layout));
        }
        assert_eq!(go(&request(), s, Side { size: s.size + 0x1000, ..s }), Err(Why::Layout));
        for r in [
            Rect { left: 1, ..WHOLE },
            Rect { top: 1, ..WHOLE },
            Rect { right: 1599, ..WHOLE },
            Rect { bottom: 901, ..WHOLE },
            Rect { right: -1600, ..WHOLE },
        ] {
            assert_eq!(go(&Request { source: r, ..request() }, s, s), Err(Why::Part));
            assert_eq!(go(&Request { destination: r, ..request() }, s, s), Err(Why::Part));
            assert_eq!(go(&Request { sub_rects: &[r], ..request() }, s, s), Err(Why::Part));
        }
        let small = Side { size: 0x10_0000, ..s };
        assert_eq!(go(&request(), small, small), Err(Why::Size));
        assert_eq!(whole_copy(&request(), (1, 2), &s, &s, 0x10_0000), Err(Why::Size));
    }

    const WINDOW: Linear = Linear { width: 1616, height: 939, pitch: 6656, dxgi_format: 87 };

    #[test]
    fn a_frame_goes_into_its_window() {
        // The client area of a window: 8 pixels in, 31 down.
        let to = Rect { left: 8, top: 31, right: 1608, bottom: 931 };
        let r = Request { destination: to, ..request() };
        let (bytes, w) = window_copy(&r, &side(HD), &WINDOW, MAX).unwrap();
        assert_eq!(bytes, 6400 * 1024);
        assert_eq!((w.pitch, w.bytes, w.count), (6656, 6656 * 939, 1));
        assert_eq!(w.remap, Remap::SwapRb);
        let whole = Part { source: (0, 0), destination: (8, 31), size: (1600, 900) };
        assert_eq!(w.parts[0], whole);
        // Visible parts: clipped to the destination, an outside one dropped.
        let subs = [
            Rect { left: 0, top: 0, right: 108, bottom: 131 },
            Rect { left: 0, top: 0, right: 8, bottom: 31 },
            Rect { left: 1000, top: 500, right: 1616, bottom: 939 },
        ];
        let r = Request { sub_rects: &subs, ..r };
        let (_, w) = window_copy(&r, &side(HD), &WINDOW, MAX).unwrap();
        assert_eq!(w.count, 2);
        assert_eq!(w.parts[0], Part { source: (0, 0), destination: (8, 31), size: (100, 100) });
        assert_eq!(w.parts[1], Part { source: (992, 469), destination: (1000, 500), size: (608, 431) });
    }

    #[test]
    fn window_formats_keep_their_colours() {
        let of = |format, dxgi_format| {
            let s = Side { format, ..side(HD) };
            window_copy(&request(), &s, &Linear { dxgi_format, ..WINDOW }, MAX).map(|(_, w)| w.remap)
        };
        assert_eq!(of(0x07, 87), Ok(Remap::None));
        assert_eq!(of(0x88, 87), Ok(Remap::None));
        assert_eq!(of(0x20, 87), Ok(Remap::SwapRb));
        assert_eq!(of(0x59, 87), Ok(Remap::SwapRb));
        assert!(matches!(of(0x09, 87), Ok(Remap::Select(_))));
        assert_eq!(of(0x36, 87), Err(Why::Pixel)); // R10G10B10A2
        assert_eq!(of(0x29, 87), Err(Why::Pixel)); // R16G16B16A16_FLOAT
        assert_eq!(of(0x20, 24), Err(Why::Destination));
    }

    #[test]
    fn window_copies_it_cannot_do_are_refused() {
        let go = |r: &Request<'_>, s: Side, d: Linear| window_copy(r, &s, &d, MAX).map(|_| ());
        let s = side(HD);
        assert_eq!(go(&request(), s, WINDOW), Ok(()));
        for bit in [1, 4, 5, 6, 7, 8, 9] {
            let r = Request { flags: 1 | 1 << bit, ..request() };
            assert_eq!(go(&r, s, WINDOW), Err(Why::Flags));
        }
        assert_eq!(go(&Request { multipass: 1, ..request() }, s, WINDOW), Err(Why::Multipass));
        assert_eq!(go(&request(), Side { system: true, ..s }, WINDOW), Err(Why::System));
        assert_eq!(go(&request(), Side { surface: None, ..s }, WINDOW), Err(Why::NoSurface));
        assert_eq!(go(&request(), Side { size: 0x1000, ..s }, WINDOW), Err(Why::Size));
        assert_eq!(go(&request(), s, Linear { width: 1599, ..WINDOW }), Err(Why::Part));
        assert_eq!(go(&request(), s, Linear { pitch: 6400, ..WINDOW }), Err(Why::Destination));
        let half = Rect { right: 800, bottom: 450, ..WHOLE };
        assert_eq!(go(&Request { destination: half, ..request() }, s, WINDOW), Err(Why::Scaled));
        let many = [half; PARTS + 1];
        assert_eq!(go(&Request { sub_rects: &many, ..request() }, s, WINDOW), Err(Why::Parts));
        let outside = [Rect { left: 1600, right: 1616, ..WHOLE }];
        assert_eq!(go(&Request { sub_rects: &outside, ..request() }, s, WINDOW), Err(Why::Part));
    }

    #[test]
    fn a_pitch_that_fits_two_pixel_sizes_is_refused() {
        // 16 texels are one GOB at 1, 2 and 4 bytes.
        let narrow = D3dSurface { width: 16, height: 16, log2_gobs_y: 1, pitch: 64 };
        let whole = Rect { right: 16, bottom: 16, ..WHOLE };
        let r = Request { source: whole, destination: whole, ..request() };
        assert_eq!(whole_copy(&r, (1, 2), &side(narrow), &side(narrow), MAX), Err(Why::Pixel));
        assert_eq!(pixel_bytes(&HD), Some(4));
        // An over-aligned pitch fits none.
        assert_eq!(pixel_bytes(&D3dSurface { pitch: 6656, ..HD }), None);
    }

    #[test]
    fn a_channel_never_passes_an_owed_copy() {
        let mut h = Holds::<3>::new();
        assert_eq!(h.visible(5), 5);
        assert!(h.push(5)); // copy A after entry 5
        assert_eq!(h.visible(8), 5); // the next frame waits
        assert!(h.push(8)); // copy B after it
        assert_eq!(h.visible(11), 5);
        // A over: B's frame may run (B waits for it), and nothing after.
        assert_eq!(h.pop(11), 8);
        assert_eq!(h.pop(11), 11);
        assert!(h.is_empty());
        assert_eq!(h.pop(12), 12);
        assert!(h.push(1) && h.push(2) && h.push(3) && !h.push(4));
        assert_eq!(h.len(), 3);
    }

    const A: Blit = Blit { source: 1, destination: 2, bytes: 64, window: None, tiled: false };
    const B: Blit = Blit { source: 3, destination: 2, bytes: 64, window: None, tiled: false };

    #[test]
    fn a_copy_goes_from_its_present_to_its_submission() {
        let mut t = Table::<4>::new();
        assert!(t.stash(0x10, A));
        assert!(t.file(0x10, 0x20, 7));
        assert!(!t.file(0x10, 0x20, 8));
        assert_eq!(t.take(0x21, 7), None);
        let token = t.take(0x20, 7).unwrap();
        assert_eq!(t.next_ready(), None);
        assert!(t.ready(token));
        assert!(!t.ready(token));
        assert_eq!(t.next_ready(), Some(Job { token, queue: 0x20, copy: A }));
        assert_eq!(t.next_ready(), None);
        t.done(token);
        assert!(t.rows.iter().all(|r| *r == FREE));
    }

    #[test]
    fn copies_run_in_the_order_they_became_ready() {
        let mut t = Table::<4>::new();
        let mut tokens = Vec::new();
        for (value, copy) in [(1, A), (2, B)] {
            assert!(t.stash(0x10, copy));
            assert!(t.file(0x10, 0x20, value));
            tokens.push(t.take(0x20, value).unwrap());
        }
        assert!(t.ready(tokens[1]));
        assert!(t.ready(tokens[0]));
        assert_eq!(t.next_ready().unwrap().token, tokens[1]);
        assert_eq!(t.next_ready().unwrap().token, tokens[0]);
    }

    #[test]
    fn a_present_that_was_never_submitted_leaves_nothing() {
        let mut t = Table::<2>::new();
        assert!(t.stash(0x10, A));
        assert!(t.stash(0x10, B)); // replaces
        assert!(t.file(0x10, 0x20, 1));
        assert!(t.stash(0x10, A));
        assert!(t.file(0x10, 0x20, 2));
        // Value 1 never came.
        assert!(t.take(0x20, 2).is_some());
        assert_eq!(t.rows.iter().filter(|r| r.step == Step::Free).count(), 1);
        assert!(t.stash(0x11, A));
        t.clear_stash(0x11);
        assert!(!t.file(0x11, 0x20, 3));
    }

    #[test]
    fn a_full_table_drops_stashes_only() {
        let mut t = Table::<2>::new();
        assert!(t.stash(1, A) && t.stash(2, A) && t.stash(3, B));
        assert!(!t.file(1, 0x20, 1));
        assert!(t.file(2, 0x20, 1) && t.file(3, 0x20, 2));
        assert!(!t.stash(4, A));
    }

    #[test]
    fn a_destroyed_queue_takes_its_copies_with_it() {
        let mut t = Table::<4>::new();
        for value in 1..=3 {
            assert!(t.stash(1, A) && t.file(1, 0x20, value));
        }
        let first = t.take(0x20, 1).unwrap();
        assert!(t.ready(first));
        assert_eq!(t.next_ready().unwrap().token, first);
        t.forget_queue(0x20);
        assert_eq!(t.take(0x20, 3), None);
        assert_eq!(t.rows.iter().filter(|r| r.step == Step::Running).count(), 1);
        t.done(first);
        assert_eq!(t.rows.iter().filter(|r| r.step != Step::Free).count(), 0);
    }

    #[test]
    fn counter_names_fit_are_unique_and_match_kmd_render() {
        let mut names: Vec<&str> = COUNTERS.to_vec();
        assert!(names
            .iter()
            .all(|n| n.len() <= 14 && n.chars().all(|c| c.is_ascii_alphanumeric())));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), COUNTERS.len());
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../kmd_render/src/ddi/native_blt.rs");
        let Ok(text) = std::fs::read_to_string(&src) else {
            return;
        };
        for n in COUNTERS {
            assert!(text.contains(&std::format!("b\"{n}\"")), "{n} is not written");
        }
        for piece in text.split("rec(b\"").skip(1) {
            let name = piece.split('"').next().unwrap_or("");
            assert!(COUNTERS.contains(&name), "{name} is not in COUNTERS");
        }
    }
}
