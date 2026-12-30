//! Completion of a Present submission on a native HW queue (`NvPrFence`).
//!
//! dxgkrnl keeps TWO monitored fences per HW queue, each with its own numbers (read in the
//! symbolised dxgkrnl / dxgmms2 26100.9711):
//!
//! * the progress fence of CreateHwQueue, which the user-mode driver's submissions complete;
//! * a fence for kernel submissions, made at the queue's first Blt Present
//!   (`DXGHWQUEUE::EnsureKmSubmissionProgressSyncObject`) and counted from 1.
//!
//! A Blt Present is `DxgkDdiPresent`, then `DxgkDdiSignalMonitoredFence` (type PresentBlt) with
//! the kernel fence, then `DxgkDdiSubmitCommandToHwQueue` with the same fence in
//! `HwQueueProgressFenceId` / `HwQueueProgressFenceCpuVa`. Hardware would release the fence at
//! the end of the DMA buffer, so after the submission.
//!
//! The order matters. On `MONITORED_FENCE_SIGNALED`, dxgmms2
//! (`VidSchiUnwaitNodeHwQueueProgress`) compares both fences of a queue with the values it saw
//! last and skips a queue where neither moved. A fence written before its packet is queued is
//! remembered as seen, and no later interrupt completes the packet until some other fence of the
//! queue moves. The next Present on the allocation then waits in `VidSchFlushDevice`.
//!
//! So the request of `SignalMonitoredFence` is not written there: the submission carries the same
//! fence and value, and [`Pending`] says when it is due: once the user-mode submissions the queue
//! had been given before it are done, and once the Present's own copy is (`native_blt`), if it
//! has one.

/// `NvPrFence` (REG_DWORD): 1 = a Present submission completes on the fence it names, written at
/// or after the submission. 0 = the earlier behaviour (written inside `SignalMonitoredFence`, and
/// the id applied to the queue's own progress fence).
pub const DEFAULT_KNOB: u32 = 1;

/// `DXGK_KERNEL_SUBMISSION_PRESENTBLT`.
pub const KERNEL_SUBMISSION_PRESENT_BLT: u32 = 2;

/// Whether a `SignalMonitoredFence` request is left to the submission that follows it: a
/// PresentBlt one, for a native queue, on a fence that is not the queue's own.
pub const fn left_to_submission(knob: u32, kind: u32, fence_cpu: u64, queue_fence_cpu: u64) -> bool {
    knob != 0
        && kind == KERNEL_SUBMISSION_PRESENT_BLT
        && fence_cpu != 0
        && fence_cpu != queue_fence_cpu
}

/// Whether a Present submission completes on a fence of its own. `false`: it names no fence or
/// the queue's own one, and its id is one of the queue's progress ids.
pub const fn own_fence(knob: u32, submit_fence_cpu: u64, queue_fence_cpu: u64) -> bool {
    knob != 0
        && submit_fence_cpu != 0
        && submit_fence_cpu % 8 == 0
        && submit_fence_cpu != queue_fence_cpu
}

/// Present submissions waiting for the user-mode work queued before them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    /// Written to the kernel fence.
    value: u64,
    /// Due once the queue's progress fence reaches this.
    after: u64,
    /// Submissions this entry stands for.
    count: u32,
    copy: CopyStep,
}

/// The copy an entry waits for: what identifies it, and when it may start (apart from
/// `Entry::after`, which grows when an entry takes over later submissions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyStep {
    None,
    Waiting { token: u32, after: u64 },
    Started { token: u32 },
}

const NONE: Entry = Entry {
    value: 0,
    after: 0,
    count: 0,
    copy: CopyStep::None,
};

/// What [`Pending::take_due`] hands out: write `value` to the kernel fence; it completes `count`
/// submissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Due {
    pub value: u64,
    pub count: u32,
}

/// The waiting Present submissions of one queue, oldest first. Both numbers only grow from one
/// submission to the next, so the due ones are always a prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pending<const N: usize> {
    entries: [Entry; N],
    len: usize,
}

impl<const N: usize> Pending<N> {
    pub const fn new() -> Self {
        assert!(N > 0);
        Self {
            entries: [NONE; N],
            len: 0,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Queue a submission that writes `value` once the progress fence reaches `after`.
    /// `false`: the table was full and the newest entry took it over. That entry's submission
    /// then completes with this one: late, never early.
    pub fn push(&mut self, value: u64, after: u64) -> bool {
        if self.append(value, after, CopyStep::None) {
            return true;
        }
        let last = &mut self.entries[N - 1];
        last.value = last.value.max(value);
        last.after = last.after.max(after);
        last.count = last.count.saturating_add(1);
        false
    }

    fn append(&mut self, value: u64, after: u64, copy: CopyStep) -> bool {
        if self.len == N {
            return false;
        }
        self.entries[self.len] = Entry {
            value,
            after,
            count: 1,
            copy,
        };
        self.len += 1;
        true
    }

    /// Whether [`Self::push_copy`] has room.
    pub const fn has_room(&self) -> bool {
        self.len < N
    }

    /// As [`Self::push`] for a submission whose copy `token` runs once the progress fence
    /// reaches `after`. `false`: no room, nothing queued.
    pub fn push_copy(&mut self, value: u64, after: u64, token: u32) -> bool {
        self.append(value, after, CopyStep::Waiting { token, after })
    }

    /// The oldest copy that may start at `progress`, once.
    pub fn start_copy(&mut self, progress: u64) -> Option<u32> {
        for e in &mut self.entries[..self.len] {
            if let CopyStep::Waiting { token, after } = e.copy {
                if after > progress {
                    return None;
                }
                e.copy = CopyStep::Started { token };
                return Some(token);
            }
        }
        None
    }

    /// Copy `token` is over (done or given up). `false`: not one of this queue's.
    pub fn finish_copy(&mut self, token: u32) -> bool {
        for e in &mut self.entries[..self.len] {
            if e.copy == (CopyStep::Started { token }) {
                e.copy = CopyStep::None;
                return true;
            }
        }
        false
    }

    /// Take every submission that is due at `progress`, as one write.
    pub fn take_due(&mut self, progress: u64) -> Option<Due> {
        let n = self.entries[..self.len]
            .iter()
            .take_while(|e| e.after <= progress && e.copy == CopyStep::None)
            .count();
        if n == 0 {
            return None;
        }
        let mut due = Due { value: 0, count: 0 };
        for e in &self.entries[..n] {
            due.value = due.value.max(e.value);
            due.count = due.count.saturating_add(e.count);
        }
        self.entries.copy_within(n..self.len, 0);
        self.len -= n;
        Some(due)
    }
}

impl<const N: usize> Default for Pending<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    const UMD_FENCE: u64 = 0xffff_8000_0000_1000;
    const KM_FENCE: u64 = 0xffff_8000_0000_2008;

    /// dxgmms2's side: a queue with its two fences, the values it saw last, and its packets
    /// `(fence index, id)`.
    struct Scheduler {
        fence: [u64; 2],
        seen: [u64; 2],
        packets: std::vec::Vec<(usize, u64)>,
    }

    impl Scheduler {
        fn new() -> Self {
            Self {
                fence: [0; 2],
                seen: [0; 2],
                packets: std::vec::Vec::new(),
            }
        }

        /// `VidSchiUnwaitNodeHwQueueProgress`.
        fn interrupt(&mut self) {
            if self.fence == self.seen {
                return;
            }
            while let Some(&(index, id)) = self.packets.first() {
                if self.fence[index] < id {
                    break;
                }
                self.packets.remove(0);
            }
            self.seen = self.fence;
        }
    }

    const KM: usize = 0;
    const UMD: usize = 1;

    #[test]
    fn a_fence_written_before_its_packet_loses_the_completion() {
        // The queue as 405.309 / 405.310 left it: one finished frame, then a Present.
        let mut s = Scheduler::new();
        s.packets.push((UMD, 1));
        s.fence[UMD] = 1;
        s.interrupt();
        assert!(s.packets.is_empty());
        // SignalMonitoredFence wrote and signalled, then the packet was queued.
        s.fence[KM] = 1;
        s.interrupt();
        s.packets.push((KM, 1));
        // However often it is signalled again, the packet stays.
        for _ in 0..3 {
            s.interrupt();
        }
        assert_eq!(s.packets.len(), 1);
    }

    #[test]
    fn a_fence_written_by_the_submission_completes_it() {
        let mut s = Scheduler::new();
        let mut p = Pending::<4>::new();
        s.packets.push((UMD, 1));
        // The Present is submitted while the frame is still being drawn.
        s.packets.push((KM, 1));
        assert!(p.push(1, 1));
        assert_eq!(p.take_due(s.fence[UMD]), None);
        // The frame ends.
        s.fence[UMD] = 1;
        let due = p.take_due(s.fence[UMD]).unwrap();
        s.fence[KM] = due.value;
        s.interrupt();
        assert!(s.packets.is_empty());
        assert!(p.is_empty());
    }

    #[test]
    fn only_present_requests_on_another_fence_are_left_to_the_submission() {
        let left = |kind, cpu| left_to_submission(1, kind, cpu, UMD_FENCE);
        assert!(left(KERNEL_SUBMISSION_PRESENT_BLT, KM_FENCE));
        // Paging and RenderGdi keep their write.
        assert!(!left(0, KM_FENCE));
        assert!(!left(1, KM_FENCE));
        assert!(!left(KERNEL_SUBMISSION_PRESENT_BLT, UMD_FENCE));
        assert!(!left(KERNEL_SUBMISSION_PRESENT_BLT, 0));
        assert!(!left_to_submission(0, KERNEL_SUBMISSION_PRESENT_BLT, KM_FENCE, UMD_FENCE));
    }

    #[test]
    fn a_submission_naming_no_other_fence_uses_the_queues() {
        assert!(own_fence(1, KM_FENCE, UMD_FENCE));
        assert!(!own_fence(1, 0, UMD_FENCE));
        assert!(!own_fence(1, UMD_FENCE, UMD_FENCE));
        assert!(!own_fence(1, KM_FENCE + 4, UMD_FENCE));
        assert!(!own_fence(0, KM_FENCE, UMD_FENCE));
    }

    #[test]
    fn a_request_left_to_the_submission_is_always_written_by_it() {
        // Whatever fence is left out at SignalMonitoredFence, the submission naming it writes it.
        for cpu in [KM_FENCE, UMD_FENCE, 0, UMD_FENCE + 8] {
            for knob in [0, 1] {
                if left_to_submission(knob, KERNEL_SUBMISSION_PRESENT_BLT, cpu, UMD_FENCE) {
                    assert!(own_fence(knob, cpu, UMD_FENCE), "{cpu:#x}");
                }
            }
        }
    }

    #[test]
    fn due_submissions_leave_in_order_as_one_write() {
        let mut p = Pending::<4>::new();
        assert!(p.push(1, 10));
        assert!(p.push(2, 10));
        assert!(p.push(3, 12));
        assert_eq!(p.take_due(9), None);
        assert_eq!(p.take_due(10), Some(Due { value: 2, count: 2 }));
        assert_eq!(p.take_due(11), None);
        assert!(p.push(4, 13));
        assert_eq!(p.take_due(u64::MAX), Some(Due { value: 4, count: 2 }));
        assert!(p.is_empty());
        assert_eq!(p.take_due(u64::MAX), None);
    }

    #[test]
    fn a_present_with_nothing_before_it_is_due_at_once() {
        let mut p = Pending::<2>::new();
        assert!(p.push(1, 0));
        assert_eq!(p.take_due(0), Some(Due { value: 1, count: 1 }));
    }

    #[test]
    fn a_copy_starts_after_the_work_before_it_and_holds_the_fence() {
        let mut p = Pending::<4>::new();
        assert!(p.push_copy(1, 5, 70));
        assert!(p.push(2, 5));
        assert_eq!(p.start_copy(4), None);
        assert_eq!(p.start_copy(5), Some(70));
        assert_eq!(p.start_copy(5), None);
        // The later Present may not complete the earlier one's fence value.
        assert_eq!(p.take_due(9), None);
        assert!(!p.finish_copy(71));
        assert!(p.finish_copy(70));
        assert!(!p.finish_copy(70));
        assert_eq!(p.take_due(9), Some(Due { value: 2, count: 2 }));
    }

    #[test]
    fn copies_start_in_order() {
        let mut p = Pending::<4>::new();
        assert!(p.push_copy(1, 5, 70) && p.push_copy(2, 6, 71));
        assert_eq!(p.start_copy(9), Some(70));
        assert_eq!(p.start_copy(9), Some(71));
        assert!(p.finish_copy(71));
        assert_eq!(p.take_due(9), None);
        assert!(p.finish_copy(70));
        assert_eq!(p.take_due(9), Some(Due { value: 2, count: 2 }));
    }

    #[test]
    fn a_full_table_does_not_delay_the_start_of_a_copy() {
        // The work after the copy is held until the copy is over: a start that waited for it
        // would never come.
        let mut p = Pending::<1>::new();
        assert!(p.has_room() && p.push_copy(1, 5, 70));
        assert!(!p.has_room() && !p.push_copy(2, 6, 71));
        assert!(!p.push(2, 6));
        assert_eq!(p.start_copy(5), Some(70));
        assert!(p.finish_copy(70));
        assert_eq!(p.take_due(5), None);
        assert_eq!(p.take_due(6), Some(Due { value: 2, count: 2 }));
    }

    #[test]
    fn a_full_table_completes_late_and_loses_none() {
        let mut p = Pending::<2>::new();
        assert!(p.push(1, 5));
        assert!(p.push(2, 6));
        assert!(!p.push(3, 7));
        assert!(!p.push(4, 8));
        assert_eq!(p.take_due(5), Some(Due { value: 1, count: 1 }));
        // 2 waits for the newest one's work.
        assert_eq!(p.take_due(7), None);
        assert_eq!(p.take_due(8), Some(Due { value: 4, count: 3 }));
        assert!(p.is_empty());
    }
}
