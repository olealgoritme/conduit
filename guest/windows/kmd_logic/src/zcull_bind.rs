//! The ZCull image of a graphics TSG (`NvZcull`, REG_DWORD, default 1): the pure half. The call
//! site is `create_queue_objects_on` in `kmd_render/src/virtio/native_channel.rs`.
//!
//! RM has no ZCull save area for a client's GR context until the client binds one, so the coarse
//! depth state a context built is lost at each context switch. NVIDIA's Windows KMD allocates the
//! image in video memory and binds it with `SEPARATE_BUFFER` for every graphics context. RM's
//! size and alignment come from `GET_ENGINE_CONTEXT_PROPERTIES` engine `GRAPHICS_ZCULL`; the
//! memory, virtual allocation and mapping are made as for the GfxP buffers (`ctxsw_preempt`).

use crate::ctxsw_preempt::{Buffer, MAX_BIND_ALIGN, PROPS_BYTES};

/// `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND` (on the subdevice).
pub const CTRL_ZCULL_BIND: u32 = 0x2080_1208;
/// `sizeof(NV2080_CTRL_GR_CTXSW_ZCULL_BIND_PARAMS)`: hClient, hChannel, vMemPtr u64, zcullMode.
pub const BIND_BYTES: usize = 24;
/// `NV2080_CTRL_CTXSW_ZCULL_MODE_SEPARATE_BUFFER`.
const MODE_SEPARATE_BUFFER: u32 = 2;
/// `NV0080_CTRL_FIFO_GET_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_GRAPHICS_ZCULL`.
const ENGINE_ID_GRAPHICS_ZCULL: u32 = 8;
/// The largest image taken from RM (GB202: 1.7 MiB).
pub const MAX_IMAGE: u64 = 32 << 20;

/// `GET_ENGINE_CONTEXT_PROPERTIES` parameters asking for the ZCull image.
pub fn props_params() -> [u8; PROPS_BYTES] {
    let mut a = [0u8; PROPS_BYTES];
    a[..4].copy_from_slice(&ENGINE_ID_GRAPHICS_ZCULL.to_le_bytes());
    a
}

/// Whether RM's answer describes an image to bind (size 0 = the engine has none).
pub fn usable(b: &Buffer) -> bool {
    b.size != 0 && b.size <= MAX_IMAGE && b.align.is_power_of_two() && b.align <= MAX_BIND_ALIGN
}

/// Bind the image at GPU address `va` to `channel`'s GR context.
pub fn bind_params(client: u32, channel: u32, va: u64) -> [u8; BIND_BYTES] {
    let mut a = [0u8; BIND_BYTES];
    a[0..4].copy_from_slice(&client.to_le_bytes());
    a[4..8].copy_from_slice(&channel.to_le_bytes());
    a[8..16].copy_from_slice(&va.to_le_bytes());
    a[16..20].copy_from_slice(&MODE_SEPARATE_BUFFER.to_le_bytes());
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_the_zcull_image_and_binds_it() {
        assert_eq!(props_params()[..4], [8, 0, 0, 0]);
        let a = bind_params(0xc1d0_0001, 0xcafe_0005, 0x12_3456_0000);
        assert_eq!(a[..4], 0xc1d0_0001u32.to_le_bytes());
        assert_eq!(a[4..8], 0xcafe_0005u32.to_le_bytes());
        assert_eq!(a[8..16], 0x12_3456_0000u64.to_le_bytes());
        assert_eq!(a[16..], [2, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn refuses_sizes_rm_should_not_report() {
        assert!(usable(&Buffer { size: 0x1b_a000, align: 0x1000 }));
        assert!(!usable(&Buffer { size: 0, align: 0x1000 }));
        assert!(!usable(&Buffer { size: MAX_IMAGE + 1, align: 0x1000 }));
        assert!(!usable(&Buffer { size: 0x1000, align: 0x3000 }));
    }
}
