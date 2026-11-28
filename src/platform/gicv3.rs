//! GICv3 driver for QEMU `virt` with `gic-version=3` (feature `gicv3`):
//! distributor at 0x0800_0000, redistributors from 0x080A_0000, CPU
//! interface through the `ICC_*_EL1` system registers.
//!
//! Needed to run under Apple's Hypervisor.framework (`-accel hvf`), which
//! only offers a GICv3. Same interface as the GICv2 driver ([`super::gic`]):
//! every interrupt is non-secure Group 1, SPIs are routed by affinity, and
//! reschedule IPIs are SGI 1.

use core::arch::asm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};

const GICD: usize = 0x0800_0000;
const GICR: usize = 0x080A_0000;
/// Each redistributor: RD_base (64 KiB) then SGI_base (64 KiB).
const GICR_STRIDE: usize = 0x2_0000;
const SGI_BASE: usize = 0x1_0000;

const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_IGROUPR: usize = 0x080;
const GICD_ISENABLER: usize = 0x100;
const GICD_ICENABLER: usize = 0x180;
const GICD_ICPENDR: usize = 0x280;
const GICD_IPRIORITYR: usize = 0x400;
const GICD_IROUTER: usize = 0x6000;
const CTLR_RWP: u32 = 1 << 31;

const GICR_WAKER: usize = 0x014;
const GICR_TYPER: usize = 0x008;
const GICR_IGROUPR0: usize = SGI_BASE + 0x080;
const GICR_ISENABLER0: usize = SGI_BASE + 0x100;
const GICR_ICENABLER0: usize = SGI_BASE + 0x180;
const GICR_ICPENDR0: usize = SGI_BASE + 0x280;
const GICR_IPRIORITYR: usize = SGI_BASE + 0x400;

/// INTID of the generic timer this kernel uses: the EL1 virtual timer
/// (PPI 11) with `timer-virt`, else the EL1 physical timer (PPI 14).
#[cfg(feature = "timer-virt")]
pub const TIMER_INTID: u32 = 27;
/// INTID of the generic timer this kernel uses (EL1 physical timer).
#[cfg(not(feature = "timer-virt"))]
pub const TIMER_INTID: u32 = 30;
/// INTID of the PL011 UART0 on QEMU `virt` (SPI 1).
pub const UART_INTID: u32 = 33;
/// SGI used for reschedule IPIs.
pub const RESCHED_SGI: u32 = 1;
const SPURIOUS: u32 = 1020;

/// MPIDR affinity (Aff3.Aff2.Aff1.Aff0 packed as in GICR_TYPER) of each
/// core, recorded by [`init_cpu`]; SPI routing and SGIs need it.
static AFFINITY: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; super::MAX_CPUS];

fn rd(addr: usize) -> u32 {
    // SAFETY: GIC MMIO, mapped as device memory.
    unsafe { read_volatile(addr as *const u32) }
}

fn wr(addr: usize, v: u32) {
    // SAFETY: GIC MMIO, mapped as device memory.
    unsafe { write_volatile(addr as *mut u32, v) }
}

fn rd64(addr: usize) -> u64 {
    // SAFETY: GIC MMIO, mapped as device memory.
    unsafe { read_volatile(addr as *const u64) }
}

fn wr64(addr: usize, v: u64) {
    // SAFETY: GIC MMIO, mapped as device memory.
    unsafe { write_volatile(addr as *mut u64, v) }
}

/// This core's affinity, packed Aff3:Aff2:Aff1:Aff0 (32 bits).
fn my_affinity() -> u64 {
    let mpidr: u64;
    // SAFETY: reading MPIDR_EL1 has no side effects.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
    (mpidr & 0xff_ffff) | ((mpidr >> 8) & 0xff00_0000)
}

fn wait_rwp() {
    while rd(GICD + GICD_CTLR) & CTLR_RWP != 0 {
        core::hint::spin_loop();
    }
}

/// Initialise the distributor (boot core only).
pub fn init_distributor() {
    wr(GICD + GICD_CTLR, 0);
    wait_rwp();
    let lines = ((rd(GICD + GICD_TYPER) & 0x1f) + 1) * 32;
    for i in (32..lines).step_by(32) {
        let r = (i as usize / 32) * 4;
        wr(GICD + GICD_ICENABLER + r, u32::MAX);
        wr(GICD + GICD_ICPENDR + r, u32::MAX);
        wr(GICD + GICD_IGROUPR + r, u32::MAX); // non-secure Group 1
    }
    wait_rwp();
    // ARE (affinity routing) and Group 1 on. With two security states the
    // non-secure view calls these ARE_NS (bit 4) and EnableGrp1A (bit 1);
    // with one (QEMU virt without EL3) bit 4 is ARE and bit 1 EnableGrp1.
    wr(GICD + GICD_CTLR, (1 << 4) | (1 << 1));
    wait_rwp();
}

/// Enable shared peripheral interrupt `intid`, routed to core `cpu`
/// (which must have run [`init_cpu`]).
pub fn enable_spi(intid: u32, cpu: usize) {
    let i = intid as usize;
    let shift = (i % 4) * 8;
    let prio = GICD + GICD_IPRIORITYR + (i / 4) * 4;
    wr(prio, (rd(prio) & !(0xff << shift)) | (0x80 << shift));
    let aff = AFFINITY[cpu].load(Ordering::Acquire);
    // IROUTER: Aff3 in [39:32], Aff2.Aff1.Aff0 in [23:0], IRM = 0.
    wr64(GICD + GICD_IROUTER + i * 8, (aff & 0xff_ffff) | ((aff >> 24) << 32));
    wr(GICD + GICD_ISENABLER + (i / 32) * 4, 1 << (i % 32));
}

/// The calling core's redistributor (matched by affinity).
fn my_redistributor() -> usize {
    let aff = my_affinity();
    let mut rd_base = GICR;
    loop {
        let typer = rd64(rd_base + GICR_TYPER);
        if typer >> 32 == aff {
            return rd_base;
        }
        if typer & (1 << 4) != 0 {
            panic!("gicv3: no redistributor for affinity {:#x}", aff);
        }
        rd_base += GICR_STRIDE;
    }
}

/// Wake this core's redistributor, enable the timer PPI and SGIs, and
/// turn on the system-register CPU interface.
pub fn init_cpu() {
    let aff = my_affinity();
    let r = my_redistributor();
    for (cpu, slot) in AFFINITY.iter().enumerate() {
        // Cores are numbered by Aff0 on QEMU virt (and so is boot.rs).
        if cpu as u64 == aff & 0xff {
            slot.store(aff, Ordering::Release);
        }
    }
    // Clear ProcessorSleep, wait until ChildrenAsleep clears.
    wr(r + GICR_WAKER, rd(r + GICR_WAKER) & !(1 << 1));
    while rd(r + GICR_WAKER) & (1 << 2) != 0 {
        core::hint::spin_loop();
    }
    wr(r + GICR_ICENABLER0, u32::MAX);
    wr(r + GICR_ICPENDR0, u32::MAX);
    wr(r + GICR_IGROUPR0, u32::MAX);
    for i in 0..8 {
        wr(r + GICR_IPRIORITYR + i * 4, 0x8080_8080);
    }
    wr(r + GICR_ISENABLER0, (1 << TIMER_INTID) | 0xffff);
    // SAFETY: CPU interface system registers of this core. SRE first, so
    // the other ICC_* accesses use the system-register interface.
    unsafe {
        asm!(
            "mrs {t}, icc_sre_el1",
            "orr {t}, {t}, #1",
            "msr icc_sre_el1, {t}",
            "isb",
            "msr icc_pmr_el1, {pmr}",
            "msr icc_bpr1_el1, xzr",
            "msr icc_ctlr_el1, xzr", // EOImode 0: EOIR also deactivates
            "mov {t}, #1",
            "msr icc_igrpen1_el1, {t}",
            "isb",
            t = out(reg) _,
            pmr = in(reg) 0xf0u64,
            options(nostack, preserves_flags)
        );
    }
}

/// Acknowledge the highest-priority pending interrupt. Returns the INTID
/// (needed for EOI) or `None` if nothing is pending.
pub fn ack() -> Option<u32> {
    let iar: u64;
    // SAFETY: reading IAR acknowledges the interrupt; caller completes it.
    unsafe { asm!("mrs {}, icc_iar1_el1", out(reg) iar, options(nostack, preserves_flags)) };
    let id = (iar & 0xff_ffff) as u32;
    if id >= SPURIOUS {
        None
    } else {
        Some(id)
    }
}

/// Signal end of interrupt for a value returned by [`ack`].
pub fn eoi(iar: u32) {
    // SAFETY: completes an interrupt this core acknowledged.
    unsafe { asm!("msr icc_eoir1_el1, {}", "isb", in(reg) iar as u64, options(nostack, preserves_flags)) };
}

/// Send SGI `sgi` to core `cpu`.
pub fn send_sgi(cpu: usize, sgi: u32) {
    let aff = AFFINITY[cpu].load(Ordering::Acquire);
    if aff == u64::MAX {
        return;
    }
    let aff0 = aff & 0xff;
    let v = ((aff >> 24) & 0xff) << 48 // Aff3
        | ((aff >> 16) & 0xff) << 32 // Aff2
        | (aff0 >> 4) << 44 // RS: which 16 of Aff0
        | ((aff >> 8) & 0xff) << 16 // Aff1
        | (sgi as u64 & 0xf) << 24
        | 1 << (aff0 & 0xf);
    // Make prior stores (e.g. run-queue updates) visible before the IPI.
    // SAFETY: barrier and an SGI generation register write.
    unsafe { asm!("dsb ish", "msr icc_sgi1r_el1, {}", "isb", in(reg) v, options(nostack, preserves_flags)) };
}
