//! MMAP and MUNMAP: placing device memory in the shared window.

use super::*;

impl NvidiaBackend {
    /// Take a mapping out of the window and give its extent back.
    ///
    /// Withdrawn first, freed second: the allocator hands a freed extent to
    /// the next mapping, and a frontend that still has the old one there
    /// (QEMU keeps every placement until it is told otherwise) refuses the
    /// new one as an overlap -- or, on a frontend that maps over it, the guest
    /// keeps reaching the old memory until something replaces it. Every path
    /// that frees a placed extent goes through here.
    pub(super) fn release_window_region(&mut self, region: &crate::shm::ShmRegion, why: &str) {
        if let Some(window) = self.window.as_ref()
            && let Err(e) = window.withdraw(region.offset, region.length)
        {
            log::warn!(
                "{why}: the window would not give back {:#x}+{:#x}: {e}",
                region.offset,
                region.length
            );
        }
        if let Err(e) = self.shm.free(region) {
            log::warn!(
                "{why}: SHM free of {:#x}+{:#x} failed: {e}",
                region.offset,
                region.length
            );
        }
    }

    // ------------------------------------------------------------------
    // MMAP / MUNMAP
    // ------------------------------------------------------------------

    /// Place a mapping the guest asked for into the shared window.
    ///
    /// The guest quotes the cookie a previous `RM_MAP_MEMORY` wrote into
    /// pLinearAddress, which is the offset within the shared window, so this
    /// only has to find the region that cookie belongs to and hand back where
    /// it sits.
    pub(super) fn handle_mmap(&mut self, payload: &[u8], resp_buf: &mut [u8]) -> usize {
        if payload.len() < size_of::<MmapReq>() {
            return self.write_error_resp(resp_buf, Status::InvalidMsgType, 0, libc::EINVAL);
        }
        let req = read_struct::<MmapReq>(payload, 0);

        // A DRM node never takes the recorded path. Its bookkeeping is keyed by
        // the file, and one open of a node holds every object a client ever
        // allocates -- so the second object's mmap would find the first one's
        // entry and hand back the first one's memory. The objects are told
        // apart by the offset, and that is what the path below keys on.
        // A UVM file maps one thing, a semaphore pool, and only at the address
        // equal to its offset -- which the window cannot give it.
        if self.handle_kinds.get(&(self.current_handle as u64)) == Some(&DeviceKind::Uvm) {
            return self.map_uvm_pool(req.size, req.offset, resp_buf);
        }

        if matches!(
            self.handle_kinds.get(&(self.current_handle as u64)),
            Some(DeviceKind::Dri(_))
        ) {
            return self.map_unrecorded(req.size, req.offset, resp_buf);
        }

        let entry = match self
            .active_maps
            .find_by_fd_handle(self.current_handle as u64)
        {
            Some(e) => e,
            None => {
                // Bookkeeping here records what RM_MAP_MEMORY armed, and that
                // is not the only ioctl that arms a mapping: NV_ESC_RM_ALLOC_MEMORY
                // names a file in the same way and arms it too, which is what
                // the descriptor at the end of its parameters is for. Measured
                // against a host run, the second 4 KiB mapping of the control
                // device is armed that way, and refusing it here is the guest
                // seeing a failed mmap where the host sees a mapping.
                //
                // Which ioctl armed it is the driver's business, not ours. The
                // file either has a mapping waiting on it, in which case
                // mapping it into the window succeeds, or it has not, in which
                // case the kernel says so -- and that answer is better than our
                // records, because the driver is the one keeping them.
                return self.map_unrecorded(req.size, req.offset, resp_buf);
            }
        };

        // What goes back is the offset within the window, not a guest physical
        // address. The backend does not know where the window sits -- the bus
        // assigns that, and this crate names no VMM -- but the guest driver
        // does, because it reads the window's address out of its own device.
        // It adds the two.
        let (offset, length) = (entry.region.offset, entry.region.length);
        // A mapping is rarely a whole number of pages -- the usermode aperture
        // is 0xc70 bytes -- and mmap always covers whole pages, so the guest
        // asking for more than the mapping holds is the normal case and not an
        // overrun. What must not happen is a request past the page the mapping
        // ends in.
        let page = 4096u64;
        let mapped_pages = length.div_ceil(page) * page;
        if req.size > mapped_pages {
            log::warn!(
                "mmap: guest asked for {:#x} bytes of a {length:#x}-byte mapping at {offset:#x}",
                req.size
            );
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL);
        }

        let need = size_of::<MsgHeader>() + size_of::<MmapResp>();
        if resp_buf.len() < need {
            return self.write_error_resp(resp_buf, Status::BufferTooSmall, 0, 0);
        }
        let mut off = self.write_hdr(resp_buf, self.current_handle, 0);
        off += write_struct(
            &mut resp_buf[off..],
            &MmapResp {
                guest_phys_addr: offset,
                size: mapped_pages,
                mapping_id: 0,
                region: 0,
            },
        );
        log::debug!("mmap: window offset {offset:#x}+{length:#x}");
        off
    }

    /// Serve an mmap on a file this backend has no record of arming.
    ///
    /// The window placement and the reply are the same as the recorded path;
    /// only the source of the length differs — the guest's request, since there
    /// is no stored region to take it from.
    pub(super) fn map_unrecorded(&mut self, size: u64, offset: u64, resp_buf: &mut [u8]) -> usize {
        let handle = self.current_handle as u64;
        let host_fd = match self.handles.get_raw(handle) {
            Ok(fd) => fd,
            Err(_) => return self.write_error_resp(resp_buf, Status::BadHandle, 0, libc::ENOENT),
        };

        // Caching follows the device, which is the same rule the recorded path
        // reaches through the flags RM returns: the control device carries
        // system memory, and a GPU device carries the card's own.
        let kind = self.handle_kinds.get(&handle).copied();
        let pgprot = match kind {
            Some(DeviceKind::Gpu(_)) | Some(DeviceKind::Dri(_)) => {
                crate::shm::PgprotKind::WriteCombine
            }
            _ => crate::shm::PgprotKind::WriteBack,
        };

        // On a DRM node the guest's offset is a real position in the file --
        // GEM_MAP_OFFSET issued it, on this very descriptor -- and the object's
        // memory is reachable nowhere else. Everywhere else the offset is a
        // cookie RM chose, which names no position at all, and mapping the file
        // there would either fail or land on unrelated memory.
        let fd_offset = match kind {
            Some(DeviceKind::Dri(_)) => offset,
            _ => 0,
        };

        // The same object mapped twice is the same memory: hand back the
        // placement that is already there rather than a second copy of it.
        if let Some(&id) = self.dri_maps.get(&(handle, fd_offset))
            && let Some(live) = self.live_maps.get(&id)
        {
            let (offset, length) = (live.region.offset, live.length);
            let need = size_of::<MsgHeader>() + size_of::<MmapResp>();
            if resp_buf.len() < need {
                return self.write_error_resp(resp_buf, Status::BufferTooSmall, 0, 0);
            }
            let mut off = self.write_hdr(resp_buf, self.current_handle, 0);
            off += write_struct(
                &mut resp_buf[off..],
                &MmapResp {
                    guest_phys_addr: offset,
                    size: length.div_ceil(4096) * 4096,
                    mapping_id: id,
                    region: 0,
                },
            );
            return off;
        }

        let length = size.max(4096);
        let region = match self.shm.alloc(length, pgprot) {
            Ok(r) => r,
            Err(e) => {
                log::error!("mmap on handle {handle}: window has no room: {e}");
                return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::ENOMEM);
            }
        };

        let Some(window) = self.window.as_ref() else {
            log::warn!("mmap on handle {handle}: no shared window to place it in");
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::ENOTSUP);
        };
        if let Err(e) = window.place(region.offset, length, host_fd, fd_offset, true) {
            log::warn!(
                "mmap on handle {handle}: nothing armed on this file, or it could \
                 not be placed: {e}"
            );
            if let Err(e) = self.shm.free(&region) {
                log::warn!("mmap on handle {handle}: freeing the unplaced region failed: {e}");
            }
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL);
        }

        log::debug!(
            "mmap on handle {handle}: placed {length:#x} bytes at window offset {:#x} \
             with no arming recorded here",
            region.offset
        );

        let offset = region.offset;
        let id = self.next_mapping_id;
        self.next_mapping_id = self.next_mapping_id.wrapping_add(1).max(1);
        self.dri_maps.insert((handle, fd_offset), id);
        self.live_maps.insert(
            id,
            LiveMap {
                key: (handle, fd_offset),
                region,
                length,
            },
        );
        self.active_maps.insert(
            offset,
            crate::mmap::MmapEntry {
                host_p_linear_address: 0,
                shm_length: length,
                h_client: 0,
                h_memory: 0,
                map_fd_handle: handle,
                region,
            },
        );

        let need = size_of::<MsgHeader>() + size_of::<MmapResp>();
        if resp_buf.len() < need {
            return self.write_error_resp(resp_buf, Status::BufferTooSmall, 0, 0);
        }
        let mut off = self.write_hdr(resp_buf, self.current_handle, 0);
        off += write_struct(
            &mut resp_buf[off..],
            &MmapResp {
                guest_phys_addr: offset,
                size: length.div_ceil(4096) * 4096,
                mapping_id: id,
                region: 0,
            },
        );
        off
    }

    /// Parse an exact-placement request. UVM pools have their own addressing
    /// contract and are never silently accepted by this native-WDDM path.
    pub(super) fn handle_mmap_at(&mut self, payload: &[u8], resp_buf: &mut [u8]) -> usize {
        if payload.len() < size_of::<MmapAtReq>() {
            return self.write_error_resp(resp_buf, Status::InvalidMsgType, 0, libc::EINVAL);
        }
        let req = read_struct::<MmapAtReq>(payload, 0);
        if self.handle_kinds.get(&(self.current_handle as u64)) == Some(&DeviceKind::Uvm) {
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL);
        }
        match req.region {
            protocol::messages::MMAP_AT_WINDOW => {
                self.map_unrecorded_at(req.size, req.offset, req.window_offset, resp_buf)
            }
            #[cfg(feature = "venus")]
            protocol::messages::MMAP_AT_VENUS => {
                self.map_in_venus_region(req.size, req.window_offset, resp_buf)
            }
            other => {
                log::warn!("mmap-at: no region {other}");
                self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL)
            }
        }
    }

    /// Serve an mmap whose shared-window offset is fixed by WDDM. This is the
    /// same object mapping protocol as `map_unrecorded`, but placement is a
    /// requirement, not a hint: no other offset is tried and no live mapping is
    /// displaced to make room.
    pub(super) fn map_unrecorded_at(
        &mut self,
        size: u64,
        offset: u64,
        window_offset: u64,
        resp_buf: &mut [u8],
    ) -> usize {
        let handle = self.current_handle as u64;
        let need = size_of::<MsgHeader>() + size_of::<MmapResp>();
        if resp_buf.len() < need {
            return self.write_error_resp(resp_buf, Status::BufferTooSmall, 0, 0);
        }
        if self.window.is_none() {
            log::warn!("mmap-at on handle {handle}: no shared window to place it in");
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::ENOTSUP);
        }
        let host_fd = match self.handles.get_raw(handle) {
            Ok(fd) => fd,
            Err(_) => return self.write_error_resp(resp_buf, Status::BadHandle, 0, libc::ENOENT),
        };
        let kind = self.handle_kinds.get(&handle).copied();
        let pgprot = match kind {
            Some(DeviceKind::Gpu(_)) | Some(DeviceKind::Dri(_)) => {
                crate::shm::PgprotKind::WriteCombine
            }
            _ => crate::shm::PgprotKind::WriteBack,
        };
        let fd_offset = match kind {
            Some(DeviceKind::Dri(_)) => offset,
            _ => 0,
        };
        let length = size.max(4096);
        let region = match self.shm.alloc_at(window_offset, length, pgprot) {
            Ok(region) => region,
            Err(e) => {
                log::warn!(
                    "mmap-at on handle {handle}: fixed window offset {window_offset:#x}+{length:#x} is unavailable: {e}"
                );
                return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::ENOMEM);
            }
        };
        let Some(window) = self.window.as_ref() else {
            unreachable!("window presence was checked before allocation");
        };
        if let Err(e) = window.place(region.offset, length, host_fd, fd_offset, true) {
            log::warn!("mmap-at on handle {handle}: fixed placement failed: {e}");
            if let Err(e) = self.shm.free(&region) {
                log::warn!("mmap-at on handle {handle}: freeing the unplaced region failed: {e}");
            }
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL);
        }
        let offset = region.offset;
        let id = self.next_mapping_id;
        self.next_mapping_id = self.next_mapping_id.wrapping_add(1).max(1);
        self.dri_maps.insert((handle, fd_offset), id);
        self.live_maps.insert(
            id,
            LiveMap {
                key: (handle, fd_offset),
                region,
                length,
            },
        );
        self.active_maps.insert(
            offset,
            crate::mmap::MmapEntry {
                host_p_linear_address: 0,
                shm_length: length,
                h_client: 0,
                h_memory: 0,
                map_fd_handle: handle,
                region,
            },
        );
        let mut off = self.write_hdr(resp_buf, self.current_handle, 0);
        off += write_struct(
            &mut resp_buf[off..],
            &MmapResp {
                guest_phys_addr: offset,
                size: length.div_ceil(4096) * 4096,
                mapping_id: id,
                region: 0,
            },
        );
        off
    }

    /// `MmapAt` into region 3: what RM armed on this GPU file, at the offset
    /// WDDM chose inside the CPU-visible memory segment. Venus blobs live in
    /// the same region, so the books are Venus's: a range either holds is
    /// refused, never replaced.
    #[cfg(feature = "venus")]
    fn map_in_venus_region(&mut self, size: u64, offset: u64, resp_buf: &mut [u8]) -> usize {
        let handle = self.current_handle as u64;
        if resp_buf.len() < size_of::<MsgHeader>() + size_of::<MmapResp>() {
            return self.write_error_resp(resp_buf, Status::BufferTooSmall, 0, 0);
        }
        // RM memory only: a DRM node's objects are told apart by a file offset
        // this request does not carry, and nothing else holds video memory.
        if !matches!(self.handle_kinds.get(&handle), Some(DeviceKind::Gpu(_))) {
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::EINVAL);
        }
        let host_fd = match self.handles.get_raw(handle) {
            Ok(fd) => fd,
            Err(_) => return self.write_error_resp(resp_buf, Status::BadHandle, 0, libc::ENOENT),
        };
        let (Some(window), Some(venus)) = (self.window.as_deref(), self.venus.as_mut()) else {
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, libc::ENOTSUP);
        };
        if let Err(errno) = venus.place_device(offset, size, host_fd, window) {
            log::warn!(
                "mmap-at on handle {handle}: region 3 {offset:#x}+{size:#x} refused: errno {errno}"
            );
            return self.write_error_resp(resp_buf, Status::IoctlFailed, 0, errno);
        }
        let id = self.next_mapping_id;
        self.next_mapping_id = self.next_mapping_id.wrapping_add(1).max(1);
        self.segment_maps.insert(id, (handle, offset));
        let mut off = self.write_hdr(resp_buf, self.current_handle, 0);
        off += write_struct(
            &mut resp_buf[off..],
            &MmapResp {
                guest_phys_addr: offset,
                size,
                mapping_id: id,
                region: protocol::messages::MMAP_AT_VENUS,
            },
        );
        off
    }

    /// Take a region 3 placement of a GPU file back out.
    #[cfg(feature = "venus")]
    fn unmap_in_venus_region(&mut self, offset: u64) {
        if let Some(venus) = self.venus.as_mut() {
            venus.withdraw_device(offset, self.window.as_deref());
        }
    }

    /// A GPU file is closing: its region 3 placements go with it.
    #[cfg(feature = "venus")]
    pub(super) fn drop_segment_maps_for_file(&mut self, handle: u64) {
        let gone: Vec<(u32, u64)> = self
            .segment_maps
            .iter()
            .filter(|(_, (h, _))| *h == handle)
            .map(|(&id, &(_, offset))| (id, offset))
            .collect();
        for (id, offset) in gone {
            self.segment_maps.remove(&id);
            self.unmap_in_venus_region(offset);
        }
    }

    pub(super) fn handle_munmap(&mut self, payload: &[u8], resp_buf: &mut [u8]) -> usize {
        if payload.len() < size_of::<MunmapReq>() {
            return self.write_error_resp(resp_buf, Status::InvalidMsgType, 0, libc::EINVAL);
        }
        let req = read_struct::<MunmapReq>(payload, 0);

        if let Some(pool) = self.aperture.remove(req.mapping_id) {
            self.unmap_uvm_pool(req.mapping_id, pool);
            return self.write_hdr(resp_buf, 0, 0);
        }

        #[cfg(feature = "venus")]
        if let Some((_, offset)) = self.segment_maps.remove(&req.mapping_id) {
            self.unmap_in_venus_region(offset);
            return self.write_hdr(resp_buf, 0, 0);
        }

        // Zero is what every mapping the RM path hands out carries: those are
        // taken back by RM_UNMAP_MEMORY, which names them by the address in
        // pLinearAddress. Reported as success so a guest tearing one down does
        // not log a failure for a mapping it never received an id for.
        let Some(live) = self.live_maps.remove(&req.mapping_id) else {
            return self.write_hdr(resp_buf, 0, 0);
        };
        self.dri_maps.remove(&live.key);

        // Emptied rather than unmapped: a hole would leave the memory slot
        // covering a range that reaches no mapping at all, and a stray access
        // there faults the VMM rather than the guest.
        if let Some(window) = self.window.as_ref()
            && let Err(e) = window.withdraw(live.region.offset, live.length)
        {
            log::warn!(
                "munmap {}: the window would not give it back: {e}",
                req.mapping_id
            );
        }
        self.active_maps.remove(live.region.offset);
        if let Err(e) = self.shm.free(&live.region) {
            log::warn!("munmap {}: freeing the window region: {e}", req.mapping_id);
        }
        log::debug!(
            "munmap {}: window offset {:#x}+{:#x} is free again",
            req.mapping_id,
            live.region.offset,
            live.length
        );
        self.write_hdr(resp_buf, 0, 0)
    }
}
