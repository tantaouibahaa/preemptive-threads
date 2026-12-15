//! Physical frame allocator.
//!
//! Hands out 4 KiB frames of board RAM that nothing else uses: everything
//! from the end of the kernel image (which includes the boot stacks and the
//! heap, see the linker scripts) to the end of the RAM the board gives the
//! ARM cores ([`crate::platform::ram_end`]: on the Pi the firmware's
//! answer, capped at [`crate::platform::memory_map::RAM_END`]).
//!
//! The pool never shares a 2 MiB block with the kernel's code (it starts
//! at the next 2 MiB boundary after `__text_end` at the earliest), so no
//! frame can sit in the one block the kernel maps executable (see
//! [`crate::arch::mmu`]).
//!
//! Frames are accessed by the kernel through its identity map, so a
//! physical address is also a valid kernel pointer. Free frames form an
//! intrusive singly linked list (the link is stored in the free frame
//! itself); frames never handed out yet are taken from a bump pointer, so
//! boot does not have to touch the whole pool. Allocated frames are zeroed.
//!
//! A bitmap with one bit per frame of RAM records which frames are
//! allocated, so [`free_frame`] can refuse a frame that is already free (a
//! double free would put it on the free list twice and hand it to two
//! owners) or that the allocator never handed out.

use crate::platform::memory_map::{RAM_END, RAM_START};
use crate::sync::IrqSpinLock;

/// Size of a frame.
pub const FRAME_SIZE: usize = 4096;

/// Most frames there can be: every frame of `RAM_START..RAM_END`.
const MAX_FRAMES: usize = (RAM_END - RAM_START) / FRAME_SIZE;

struct Pool {
    start: usize,
    end: usize,
    bump: usize,
    free_list: usize,
    free: usize,
    /// Bit `(pa - RAM_START) / FRAME_SIZE` is set while frame `pa` is
    /// allocated.
    used: [u64; MAX_FRAMES.div_ceil(64)],
}

impl Pool {
    /// Word index and mask of `pa`'s bit in `used`.
    fn bit(pa: usize) -> (usize, u64) {
        let i = (pa - RAM_START) / FRAME_SIZE;
        (i / 64, 1 << (i % 64))
    }

    /// Whether `pa` is a frame of the pool that was handed out at least once.
    fn handed_out(&self, pa: usize) -> bool {
        pa.is_multiple_of(FRAME_SIZE) && pa >= self.start && pa < self.bump
    }

    fn is_used(&self, pa: usize) -> bool {
        let (w, m) = Self::bit(pa);
        self.used[w] & m != 0
    }

    fn set_used(&mut self, pa: usize, used: bool) {
        let (w, m) = Self::bit(pa);
        if used {
            self.used[w] |= m;
        } else {
            self.used[w] &= !m;
        }
    }
}

static POOL: IrqSpinLock<Pool> =
    IrqSpinLock::new(Pool { start: 0, end: 0, bump: 0, free_list: 0, free: 0, used: [0; MAX_FRAMES.div_ceil(64)] });

/// Why [`try_free_frame`] refused a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeError {
    /// Not a frame of the pool the allocator has handed out (unaligned,
    /// outside the pool, or never allocated).
    BadFrame,
    /// The frame is already free.
    DoubleFree,
}

/// Frame allocator counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames managed by the allocator.
    pub total: usize,
    /// Frames currently free.
    pub free: usize,
}

/// Hand the RAM after the kernel image to the allocator. Called once at boot.
pub(crate) fn init() {
    let (_, kernel_end) = crate::arch::boot::kernel_region();
    // The 2 MiB block holding the kernel's code is split into pages by
    // BOOT_L3; keep every frame out of it (the heap and boot stacks
    // already put the image's end far beyond it).
    let (_, text_end) = crate::arch::boot::kernel_text();
    // RAM_START is 0 on the Pi, so `max` is a no-op there.
    #[allow(clippy::unnecessary_min_or_max)]
    let start = kernel_end.max(RAM_START).max(text_end.next_multiple_of(1 << 21)).next_multiple_of(FRAME_SIZE);
    let end = crate::platform::ram_end().min(RAM_END) & !(FRAME_SIZE - 1);
    let mut p = POOL.lock();
    p.start = start;
    p.end = end.max(start);
    p.bump = start;
    p.free_list = 0;
    p.free = (p.end - start) / FRAME_SIZE;
    p.used.fill(0);
}

/// Allocate one zeroed frame. Returns its physical address.
pub fn alloc_frame() -> Option<usize> {
    let pa = {
        let mut p = POOL.lock();
        let pa = if p.free_list != 0 {
            let pa = p.free_list;
            // A free-list link overwritten through a stale pointer would
            // hand out a frame in use (or not a frame at all).
            assert!(p.handed_out(pa) && !p.is_used(pa), "alloc_frame: corrupt free list ({:#x})", pa);
            // SAFETY: a free frame holds the address of the next free frame.
            p.free_list = unsafe { (pa as *const usize).read() };
            pa
        } else if p.bump < p.end {
            let pa = p.bump;
            p.bump += FRAME_SIZE;
            pa
        } else {
            return None;
        };
        p.set_used(pa, true);
        p.free -= 1;
        pa
    };
    // SAFETY: the frame is ours now and identity mapped as normal memory.
    unsafe { core::ptr::write_bytes(pa as *mut u8, 0, FRAME_SIZE) };
    Some(pa)
}

/// Return a frame obtained from [`alloc_frame`], or say why not: a frame
/// that is already free, or not one the allocator handed out, is left
/// alone.
pub fn try_free_frame(pa: usize) -> Result<(), FreeError> {
    let mut p = POOL.lock();
    if !p.handed_out(pa) {
        return Err(FreeError::BadFrame);
    }
    if !p.is_used(pa) {
        return Err(FreeError::DoubleFree);
    }
    p.set_used(pa, false);
    // SAFETY: the frame was allocated by us and is no longer used by its
    // owner; the first word becomes the free-list link.
    unsafe { (pa as *mut usize).write(p.free_list) };
    p.free_list = pa;
    p.free += 1;
    Ok(())
}

/// Return a frame obtained from [`alloc_frame`]. Panics if the frame is
/// already free (a double free) or not one the allocator handed out.
pub fn free_frame(pa: usize) {
    match try_free_frame(pa) {
        Ok(()) => {}
        Err(FreeError::BadFrame) => panic!("free_frame: bad frame {:#x}", pa),
        Err(FreeError::DoubleFree) => panic!("free_frame: double free of frame {:#x}", pa),
    }
}

/// Current counters.
pub fn frame_stats() -> FrameStats {
    let p = POOL.lock();
    FrameStats { total: (p.end - p.start) / FRAME_SIZE, free: p.free }
}
