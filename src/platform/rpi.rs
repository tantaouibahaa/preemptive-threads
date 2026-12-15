//! Raspberry Pi Zero 2 W / Raspberry Pi 3 (BCM2837) and QEMU `raspi3b`.

use super::mailbox::{self, FirmwareInfo, MailboxError};
use super::{bcm2836, pl011::Pl011, Irq};
use crate::arch;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Human-readable board name.
pub const NAME: &str = "Raspberry Pi (BCM2837)";

/// PL011 (UART0) on GPIO14 (TXD) / GPIO15 (RXD).
pub static UART: Pl011 = Pl011::new(0x3f20_1000);

const GPIO_BASE: usize = 0x3f20_0000;
const GPFSEL1: usize = GPIO_BASE + 0x04;
const GPFSEL2: usize = GPIO_BASE + 0x08;
const GPFSEL3: usize = GPIO_BASE + 0x0c;
const GPSET0: usize = GPIO_BASE + 0x1c;
const GPCLR0: usize = GPIO_BASE + 0x28;
const GPPUD: usize = GPIO_BASE + 0x94;
const GPPUDCLK0: usize = GPIO_BASE + 0x98;
const GPPUDCLK1: usize = GPIO_BASE + 0x9c;
const PUD_OFF: u32 = 0;
const PUD_UP: u32 = 2;

/// Translation tables for the BCM2837 physical map.
pub mod memory_map {
    use crate::arch::mmu::{device_block, normal_block};

    const fn l2() -> [u64; 512] {
        let mut t = [0u64; 512];
        let mut i = 0;
        while i < 512 {
            let addr = (i as u64) << 21;
            // 0x3F00_0000..0x4000_0000 is the peripheral window. Between
            // the ARM's RAM and it is the GPU's memory (or nothing): left
            // unmapped, so a stray access faults instead of corrupting it.
            // The entry of the kernel's block (linked at 0x8_0000) is
            // patched at boot to point at BOOT_L3.
            t[i] = if addr >= 0x3f00_0000 {
                device_block(addr)
            } else if addr < RAM_END as u64 {
                normal_block(addr)
            } else {
                0
            };
            i += 1;
        }
        t
    }

    const fn l1() -> [u64; 512] {
        let mut t = [0u64; 512];
        // t[0] is patched at boot to point at the level-2 table.
        t[1] = device_block(0x4000_0000); // ARM-local peripherals
        t
    }

    /// Start of the RAM the ARM cores may use.
    pub const RAM_START: usize = 0;
    /// Most RAM the ARM cores use. The Pi Zero 2 W has 512 MiB shared with
    /// the GPU, whose carve-out sits at the top (its size depends on
    /// `gpu_mem` in `config.txt`); 448 MiB leaves 64 MiB for the GPU, the
    /// firmware default. QEMU `raspi3b` has 1 GiB, of which this uses the
    /// same 448 MiB. At boot the firmware is asked for the real range, and
    /// the kernel uses whichever ends first (see [`super::ram_end`]).
    pub const RAM_END: usize = 0x1c00_0000;

    /// Level-1 entries (1 GiB each).
    pub const L1_ENTRIES: [u64; 512] = l1();
    /// Level-2 entries for the first GiB, which holds the kernel (2 MiB
    /// each).
    pub const L2_ENTRIES: [u64; 512] = l2();
}

/// What the firmware said at boot (`None` before [`early_init`]).
static FIRMWARE: IrqSpinLock<Option<Result<FirmwareInfo, MailboxError>>> = IrqSpinLock::new(None);
/// End of the RAM the kernel uses: the firmware's answer, capped at
/// [`memory_map::RAM_END`].
static RAM_END_USED: AtomicUsize = AtomicUsize::new(memory_map::RAM_END);

/// End of the RAM the kernel uses (the frame allocator's limit).
pub fn ram_end() -> usize {
    RAM_END_USED.load(Ordering::Relaxed)
}

/// Ask the firmware how much RAM the ARM has; use less than the hardcoded
/// limit if it says so, and unmap the 2 MiB blocks beyond.
fn probe_memory() {
    let info = mailbox::query();
    if let Ok(fw) = info {
        let kernel_end = arch::boot::kernel_region().1;
        let end = fw.arm_base as usize + fw.arm_size as usize;
        if fw.arm_base == 0 && end >= kernel_end && end < memory_map::RAM_END {
            RAM_END_USED.store(end, Ordering::Relaxed);
            // SAFETY: nothing lives above the kernel image yet, and no user
            // address space exists.
            unsafe { arch::mmu::unmap_boot_blocks(end.next_multiple_of(1 << 21), memory_map::RAM_END) };
        }
    }
    *FIRMWARE.lock() = Some(info);
}

/// What the firmware reported at boot, if the query worked.
pub fn firmware_info() -> Option<FirmwareInfo> {
    FIRMWARE.lock().and_then(|r| r.ok())
}

/// The board's model, from the firmware's board revision (new-style
/// revision codes, bits 4-11), or [`NAME`] if it is unknown or the query
/// failed. QEMU `raspi3b` reports a Pi 3 Model B (0xa02082).
pub fn machine_name() -> &'static str {
    let Some(fw) = firmware_info() else { return NAME };
    if fw.board_revision & (1 << 23) == 0 {
        return NAME;
    }
    match (fw.board_revision >> 4) & 0xff {
        0x08 => "Raspberry Pi 3 Model B",
        0x0a => "Raspberry Pi Compute Module 3",
        0x0d => "Raspberry Pi 3 Model B+",
        0x0e => "Raspberry Pi 3 Model A+",
        0x10 => "Raspberry Pi Compute Module 3+",
        0x12 => "Raspberry Pi Zero 2 W",
        _ => NAME,
    }
}

/// Print what the firmware reported and the RAM range in use (boot
/// breadcrumbs).
pub fn print_boot_info() {
    let end = ram_end();
    match *FIRMWARE.lock() {
        Some(Ok(fw)) => crate::println!(
            "[boot] ram {:#x}-{:#x} ({} MiB; firmware: {:#x}+{:#x}), board rev {:#x}, firmware {:#x}",
            memory_map::RAM_START,
            end,
            (end - memory_map::RAM_START) >> 20,
            fw.arm_base,
            fw.arm_size,
            fw.board_revision,
            fw.firmware_revision
        ),
        Some(Err(e)) => crate::println!(
            "[boot] WARNING: firmware memory query failed ({:?}); assuming ram {:#x}-{:#x}",
            e,
            memory_map::RAM_START,
            end
        ),
        None => {}
    }
}

/// Full system barrier: the BCM2837's peripherals sit on different AXI
/// ports, so accesses to two of them (or to one and to RAM) are only
/// ordered with a DSB in between.
#[inline(always)]
fn dsb() {
    // SAFETY: barrier only.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Wait at least `ns` nanoseconds on the generic counter (independent of
/// the core clock, unlike a spin loop).
fn delay_ns(ns: u64) {
    let end = arch::timer::counter() + arch::timer::ns_to_ticks(ns) + 1;
    while arch::timer::counter() < end {
        core::hint::spin_loop();
    }
}

/// Set the pull-up/down of the GPIOs in `mask0` (0-31) and `mask1` (32-53)
/// with the BCM2835 GPPUD/GPPUDCLK sequence: each step must be held for at
/// least 150 cycles of the VPU clock (at most 400 MHz, so 375 ns); 2 us is
/// used.
///
/// # Safety
///
/// GPIO MMIO; the pins must belong to the caller.
unsafe fn set_pull(pud: u32, mask0: u32, mask1: u32) {
    use core::ptr::write_volatile;
    // SAFETY: forwarded to the caller.
    unsafe {
        write_volatile(GPPUD as *mut u32, pud);
        dsb();
        delay_ns(2_000);
        write_volatile(GPPUDCLK0 as *mut u32, mask0);
        write_volatile(GPPUDCLK1 as *mut u32, mask1);
        dsb();
        delay_ns(2_000);
        write_volatile(GPPUD as *mut u32, PUD_OFF);
        write_volatile(GPPUDCLK0 as *mut u32, 0);
        write_volatile(GPPUDCLK1 as *mut u32, 0);
        dsb();
    }
}

/// The green ACT LED of the Pi Zero 2 W: GPIO29, active low. (Other
/// BCM2837 boards may wire their LED differently; QEMU `raspi3b` just
/// records the pin's level.)
const ACT_LED: u32 = 29;

/// Make GPIO29 an output (GPFSEL2 bits 27-29 = 0b001). No lock: only this
/// pin's bits change, and it runs at boot or in the panic path with the
/// other cores stopped.
fn act_led_output() {
    use core::ptr::{read_volatile, write_volatile};
    // SAFETY: GPIO MMIO, only GPIO29's function bits are changed.
    unsafe {
        dsb();
        let sel = read_volatile(GPFSEL2 as *const u32);
        write_volatile(GPFSEL2 as *mut u32, (sel & !(7 << 27)) | (1 << 27));
        dsb();
    }
}

/// Turn the ACT LED on or off. GPSET0/GPCLR0 only change the pins whose
/// bits are set, so this needs no lock and works with IRQs masked.
pub fn set_act_led(on: bool) {
    // Active low: on = drive the pin low.
    let reg = if on { GPCLR0 } else { GPSET0 };
    // SAFETY: GPIO MMIO; the write only affects GPIO29.
    unsafe {
        dsb();
        core::ptr::write_volatile(reg as *mut u32, 1 << ACT_LED);
        dsb();
    }
}

/// Whether core 0's timer tick blinks the ACT LED (see [`set_heartbeat`]).
static HEARTBEAT: AtomicBool = AtomicBool::new(true);
/// Counter value of the heartbeat's next toggle, and the LED state.
static HEARTBEAT_NEXT: AtomicU64 = AtomicU64::new(0);
static HEARTBEAT_ON: AtomicBool = AtomicBool::new(false);

/// Stop (or restart) the heartbeat, e.g. to drive the LED with
/// [`set_act_led`] instead. On by default.
pub fn set_heartbeat(enabled: bool) {
    HEARTBEAT.store(enabled, Ordering::Relaxed);
}

/// Called on core 0's timer tick: toggle the ACT LED every 500 ms (a 1 Hz
/// blink), timed on the counter so the tick rate does not matter.
pub(crate) fn heartbeat() {
    if !HEARTBEAT.load(Ordering::Relaxed) {
        return;
    }
    let now = arch::timer::counter();
    let due = HEARTBEAT_NEXT.load(Ordering::Relaxed);
    if now < due {
        return;
    }
    let half = arch::timer::frequency() / 2;
    let next = if due + half > now { due + half } else { now + half };
    HEARTBEAT_NEXT.store(next, Ordering::Relaxed);
    let on = !HEARTBEAT_ON.load(Ordering::Relaxed);
    HEARTBEAT_ON.store(on, Ordering::Relaxed);
    set_act_led(on);
}

/// After a panic or a fatal exception: blink the ACT LED at 5 Hz (100 ms
/// on, 100 ms off) forever, on this core, with every exception masked.
/// Takes no lock and only busy-waits on the counter, so it works however
/// the kernel died.
// Unused with semihosting: the test kernels exit QEMU instead.
#[cfg_attr(feature = "semihosting", allow(dead_code))]
pub(crate) fn panic_blink() -> ! {
    // SAFETY: masking exceptions at EL1 is always allowed.
    unsafe { core::arch::asm!("msr daifset, #0xf", options(nomem, nostack, preserves_flags)) };
    HEARTBEAT.store(false, Ordering::Relaxed);
    act_led_output();
    let freq = match arch::timer::frequency() {
        0 => 19_200_000, // the Pi's crystal, if nobody set CNTFRQ
        f => f,
    };
    let mut on = true;
    loop {
        set_act_led(on);
        let end = arch::timer::counter() + freq / 10;
        while arch::timer::counter() < end {
            core::hint::spin_loop();
        }
        on = !on;
    }
}

/// Bring up the console: GPIO14/15 to ALT0 (PL011) with a pull-up on RXD
/// (an unconnected RX then reads idle instead of noise) and none on TXD,
/// GPIO32/33 (where the firmware puts the PL011 for Bluetooth) to plain
/// inputs, then 115200 8N1 assuming the firmware's 48 MHz UART clock
/// (`init_uart_clock=48000000`: IBRD 26, FBRD 3). GPIO29 (the ACT LED)
/// becomes an output, LED off.
pub fn early_init(_boot_el: u8) {
    use core::ptr::{read_volatile, write_volatile};
    // SAFETY: GPIO MMIO, only pins 14, 15, 32 and 33 are touched.
    unsafe {
        dsb();
        let mut sel = read_volatile(GPFSEL3 as *const u32);
        sel &= !((7 << 6) | (7 << 9)); // GPIO32/33: input
        write_volatile(GPFSEL3 as *mut u32, sel);
        let mut sel = read_volatile(GPFSEL1 as *const u32);
        sel &= !((7 << 12) | (7 << 15));
        sel |= (4 << 12) | (4 << 15); // GPIO14/15: ALT0
        write_volatile(GPFSEL1 as *mut u32, sel);
        set_pull(PUD_OFF, 1 << 14, 0);
        set_pull(PUD_UP, 1 << 15, 0);
        UART.init((26, 3));
        dsb();
    }
    // The ACT LED, for the heartbeat and the panic blink.
    act_led_output();
    set_act_led(false);
    probe_memory();
}

/// Global interrupt controller setup: disable every peripheral and
/// ARM-local source the firmware may have left on; only what the kernel
/// handles is enabled afterwards.
pub fn irq_init_global() {
    bcm2836::init_global();
}

/// Per-core interrupt routing.
pub fn irq_init_cpu(cpu: usize) {
    bcm2836::init_cpu(cpu);
}

/// BCM2835 sources disabled by [`dispatch_irqs`] because they fired
/// without being enabled.
static SILENCED_BASIC: AtomicU32 = AtomicU32::new(0);
static SILENCED_IRQS: AtomicU64 = AtomicU64::new(0);

/// Handle every pending interrupt source of the calling core.
///
/// A source the kernel did not enable is disabled on the spot and reported
/// as [`Irq::Other`] (counted by the kernel), so it cannot storm.
pub fn dispatch_irqs(mut handler: impl FnMut(Irq)) {
    let cpu = arch::cpu_id();
    let src = bcm2836::pending(cpu);
    if src & bcm2836::MBOX0 != 0 {
        bcm2836::take_mailbox0(cpu);
        handler(Irq::Reschedule);
    }
    if src & bcm2836::CNTPNSIRQ != 0 {
        handler(Irq::Timer);
    }
    if src & bcm2836::GPU_IRQ != 0 {
        // Peripheral interrupts go through the BCM2835 controller; only the
        // PL011 is enabled there.
        let (basic, irqs) = bcm2836::gpu_pending_all();
        let uart = 1u64 << bcm2836::GPU_IRQ_UART;
        if irqs & uart != 0 {
            handler(Irq::Uart);
        }
        // Report each stray source once, in case the pending registers
        // also show sources that are already disabled.
        let basic = basic & !SILENCED_BASIC.fetch_or(basic, Ordering::Relaxed);
        let stray = irqs & !uart;
        let stray = stray & !SILENCED_IRQS.fetch_or(stray, Ordering::Relaxed);
        if basic != 0 || stray != 0 {
            bcm2836::disable_gpu_irqs(basic, stray);
            handler(Irq::Other(bcm2836::GPU_IRQ));
        }
    }
    let other = src & !(bcm2836::MBOX0 | bcm2836::CNTPNSIRQ | bcm2836::GPU_IRQ);
    if other != 0 {
        bcm2836::silence_local(cpu, other);
        handler(Irq::Other(other));
    }
}

/// Deliver the console UART's interrupt (BCM2835 IRQ 57) to core 0 (see
/// [`Irq::Uart`]).
pub fn enable_uart_irq() {
    UART.enable_rx_irq();
    bcm2836::enable_gpu_irq(bcm2836::GPU_IRQ_UART, 0);
}

/// Ask `cpu` to run its scheduler.
pub fn send_resched_ipi(cpu: usize) {
    bcm2836::send_mailbox0(cpu, 1);
}

/// Release a secondary core through the firmware spin table: core n polls
/// the 64-bit word at 0xD8 + 8n and jumps there once it is non-zero.
pub fn start_cpu(cpu: usize, entry: usize) -> bool {
    if cpu == 0 || cpu >= super::MAX_CPUS {
        return false;
    }
    let slot = 0xd8 + 8 * cpu;
    // SAFETY: the spin-table words live in the (identity mapped) first page,
    // reserved by the firmware for exactly this purpose.
    unsafe { core::ptr::write_volatile(slot as *mut u64, entry as u64) };
    // The parked core reads the slot with its MMU and caches off.
    arch::dcache_clean_inval(slot);
    arch::sev();
    true
}
