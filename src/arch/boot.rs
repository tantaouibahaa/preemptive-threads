//! Boot path for the primary and secondary cores.
//!
//! Every core goes through the same steps before running Rust code:
//!
//! 1. Drop from EL3 or EL2 to EL1h, writing every EL2 control register it
//!    relies on in full (SCTLR_EL2, HCR_EL2, VTTBR_EL2, CNTHCTL_EL2,
//!    CNTVOFF_EL2, MDCR_EL2, CPTR_EL2, HSTR_EL2, VPIDR/VMPIDR_EL2,
//!    SCTLR_EL1): their reset values are UNKNOWN on hardware.
//! 2. Pick its boot stack: `__boot_stacks_top - cpu * BOOT_STACK_SIZE`.
//! 3. Enable FP/SIMD, the MMU (identity map, caches on) and install VBAR_EL1.
//!
//! The primary core additionally fills in the kernel's translation tables
//! (the level-1 and level-2 entries leading to the kernel image, and the
//! level-3 table of the 2 MiB block holding its code), clears `.bss`
//! and calls `boot_primary` with the exception level it was
//! entered at. Secondary cores enter at `__pt_secondary_entry` (released by
//! PSCI `CPU_ON` on QEMU virt or by the spin table on the Raspberry Pi) and
//! call `boot_secondary`.
//!
//! The boot stack of each core later becomes the stack of that core's idle
//! thread.

use core::arch::global_asm;

/// Size of each per-core boot stack (must match the linker scripts).
pub const BOOT_STACK_SIZE: usize = 0x10000;

global_asm!(
    r#"
.section .text.boot, "ax"
.global _start
_start:
    mrs     x19, mpidr_el1
    and     x19, x19, #0xff
    cbz     x19, 1f
    // A secondary core entered the image directly (QEMU starts every core
    // at the ELF entry). Behave like the Pi firmware: wait until the boot
    // core writes an entry address into spin-table slot 0xD8 + 8 * cpu.
    mov     x9, #0xd8
    add     x9, x9, x19, lsl #3
6:  wfe
    ldr     x10, [x9]
    cbz     x10, 6b
    br      x10
0:  wfe
    b       0b
1:
    // Keep what the firmware passed in x0 (the Pi's device tree).
    adrp    x9, __pt_boot_dtb
    str     x0, [x9, :lo12:__pt_boot_dtb]
.if {garbage}
    bl      __pt_garbage_regs
    bl      __pt_garbage_ram
.endif
    mrs     x20, CurrentEL
    lsr     x20, x20, #2
    bl      __pt_el_to_el1

    adrp    x9, __boot_stacks_top
    add     x9, x9, :lo12:__boot_stacks_top
    mov     sp, x9

    // The kernel's tables, written with the MMU off (secondary cores only
    // load them). x10 = __kernel_start.
    adrp    x10, __kernel_start
    add     x10, x10, :lo12:__kernel_start
    // BOOT_L1[__kernel_start >> 30] = &BOOT_L2 | table descriptor
    adrp    x9, {l2}
    add     x9, x9, :lo12:{l2}
    orr     x9, x9, #3
    adrp    x11, {l1}
    add     x11, x11, :lo12:{l1}
    lsr     x12, x10, #30
    str     x9, [x11, x12, lsl #3]
    // BOOT_L2[(__kernel_start >> 21) % 512] = &BOOT_L3 | table descriptor
    adrp    x9, {l3}
    add     x9, x9, :lo12:{l3}
    orr     x13, x9, #3
    adrp    x11, {l2}
    add     x11, x11, :lo12:{l2}
    ubfx    x12, x10, #21, #9
    str     x13, [x11, x12, lsl #3]
    // BOOT_L3[i] (page pa = block base + i * 4 KiB) = pa | KERNEL_TEXT_PAGE
    // for __kernel_start <= pa < __text_end, else pa | KERNEL_DATA_PAGE.
    // The linker scripts check that the text fits in this one block.
    and     x11, x10, #0xffffffffffe00000
    adrp    x12, __text_end
    add     x12, x12, :lo12:__text_end
    ldr     x13, ={data_page}
    ldr     x14, ={text_page}
    mov     x15, #0
7:  add     x16, x11, x15, lsl #12
    orr     x17, x16, x13
    cmp     x16, x10
    b.lo    8f
    cmp     x16, x12
    b.hs    8f
    orr     x17, x16, x14
8:  str     x17, [x9, x15, lsl #3]
    add     x15, x15, #1
    cmp     x15, #512
    b.lo    7b
    dsb     sy

    bl      __pt_cpu_setup

    adrp    x9, __bss_start
    add     x9, x9, :lo12:__bss_start
    adrp    x10, __bss_end
    add     x10, x10, :lo12:__bss_end
2:  cmp     x9, x10
    b.hs    3f
    stp     xzr, xzr, [x9], #16
    b       2b
3:
    mov     x0, x20
    bl      {primary}
    b       0b

.global __pt_secondary_entry
__pt_secondary_entry:
.if {garbage}
    bl      __pt_garbage_regs
.endif
    mrs     x19, mpidr_el1
    and     x19, x19, #0xff
    bl      __pt_el_to_el1

    adrp    x9, __boot_stacks_top
    add     x9, x9, :lo12:__boot_stacks_top
    mov     x10, #{stack_size}
    msub    x9, x19, x10, x9
    mov     sp, x9

    bl      __pt_cpu_setup

    mov     x0, x19
    bl      {secondary}
    b       0b

// Drop to EL1h. Clobbers x9 only; returns through x30.
__pt_el_to_el1:
    mrs     x9, CurrentEL
    lsr     x9, x9, #2
    cmp     x9, #2
    b.eq    5f
    b.hi    4f
    ret
4:  // EL3 -> EL2 (non-secure, AArch64 EL2, HVC enabled). Only QEMU's
    // raspi3b ELF boot gets here; the Pi firmware's armstub already did it.
    ldr     x9, =0x5b1
    msr     scr_el3, x9
    msr     cptr_el3, xzr
    msr     mdcr_el3, xzr           // no debug/PMU traps to EL3
    ldr     x9, ={sctlr_el2}
    msr     sctlr_el2, x9           // EL2 runs with its MMU and caches off
    mov     x9, #0x3c9
    msr     spsr_el3, x9
    adr     x9, 5f
    msr     elr_el3, x9
    eret
5:  // EL2 -> EL1. Every register is written in full: on real hardware
    // most of their reset values are UNKNOWN (QEMU zeroes them).
    ldr     x9, ={sctlr_el2}
    msr     sctlr_el2, x9
    isb
    mov     x9, #(1 << 31)          // HCR_EL2.RW: EL1 is AArch64, no traps
    msr     hcr_el2, x9
    // VMID 0 on every core. Stage 2 is off (HCR_EL2.VM = 0), but EL1&0 TLB
    // entries are still tagged with the VMID: with a different UNKNOWN
    // value per core, `tlbi ...is` from one core would miss the others.
    msr     vttbr_el2, xzr
    mov     x9, #3                  // CNTHCTL_EL2: EL1PCTEN | EL1PCEN (EL1 owns the
    msr     cnthctl_el2, x9         // physical timer), event stream off
    msr     cntvoff_el2, xzr
    msr     cnthp_ctl_el2, xzr      // EL2 timer off
    // MDCR_EL2: no debug or PMU traps, every PMU counter visible to EL1
    // (HPMN = PMCR_EL0.N), EL2 counting off.
    mrs     x9, pmcr_el0
    ubfx    x9, x9, #11, #5
    msr     mdcr_el2, x9
    mov     x9, #0x33ff             // CPTR_EL2: do not trap FP/SIMD
    msr     cptr_el2, x9
    msr     hstr_el2, xzr
    mrs     x9, midr_el1
    msr     vpidr_el2, x9
    mrs     x9, mpidr_el1
    msr     vmpidr_el2, x9
.if {gicv3}
    // GICv3: let EL1 use the system-register CPU interface (ICC_SRE_EL2:
    // SRE | DFB | DIB | Enable), no virtual interrupts (ICH_HCR_EL2).
    mov     x9, #0xf
    msr     icc_sre_el2, x9
    isb
    msr     ich_hcr_el2, xzr
.endif
    ldr     x9, ={sctlr_off}
    msr     sctlr_el1, x9
    mov     x9, #0x3c5              // EL1h, DAIF masked
    msr     spsr_el2, x9
    msr     elr_el2, x30
    eret

// FP/SIMD on, MMU + caches on, vector table installed. Clobbers x9.
__pt_cpu_setup:
    mov     x9, #(3 << 20)
    msr     cpacr_el1, x9
    // UNKNOWN at reset on hardware: no software step or debug exceptions,
    // no EL0 PMU access, both EL1 timers off until the scheduler arms one.
    msr     mdscr_el1, xzr
    msr     pmuserenr_el0, xzr
    msr     tpidrro_el0, xzr        // nothing left over for EL0 to read
    // No per-core data yet: fatal_exception reads TPIDR_EL1 as a pointer
    // when it is non-zero, and the vectors are installed below.
    msr     tpidr_el1, xzr
    msr     cntp_ctl_el0, xzr
    msr     cntv_ctl_el0, xzr
    // CNTKCTL_EL1: EL0 may read the counters (EL0PCTEN, EL0VCTEN) but not
    // touch the timers, so user code cannot disturb the scheduler tick.
    mov     x9, #3
    msr     cntkctl_el1, x9
    ldr     x9, ={mair}
    msr     mair_el1, x9
    ldr     x9, ={tcr}
    msr     tcr_el1, x9
    adrp    x9, {l1}
    add     x9, x9, :lo12:{l1}
    msr     ttbr0_el1, x9
    dsb     sy
    tlbi    vmalle1
    ic      iallu
    dsb     sy
    isb
    ldr     x9, ={sctlr_on}
    msr     sctlr_el1, x9
    isb
    adrp    x9, {vectors}
    add     x9, x9, :lo12:{vectors}
    msr     vbar_el1, x9
    isb
    ret
.ltorg

.section .data
.balign 8
// In .data, not .bss: written before .bss is cleared.
.global __pt_boot_dtb
__pt_boot_dtb:
    .quad 0
"#,
    l1 = sym super::mmu::BOOT_L1,
    l2 = sym super::mmu::BOOT_L2,
    l3 = sym super::mmu::BOOT_L3,
    text_page = const super::mmu::KERNEL_TEXT_PAGE,
    data_page = const super::mmu::KERNEL_DATA_PAGE,
    primary = sym crate::kernel::boot_primary,
    secondary = sym crate::kernel::boot_secondary,
    vectors = sym super::vectors::__pt_vectors,
    stack_size = const BOOT_STACK_SIZE,
    mair = const super::mmu::MAIR,
    tcr = const super::mmu::TCR,
    sctlr_on = const super::mmu::SCTLR_MMU_ON,
    sctlr_off = const super::mmu::SCTLR_MMU_OFF,
    sctlr_el2 = const SCTLR_EL2_OFF,
    gicv3 = const cfg!(feature = "gicv3") as u8,
    garbage = const cfg!(feature = "garbage-reset") as u8,
);

/// SCTLR_EL2 while the boot code runs at EL2: the ARMv8.0 RES1 bits only
/// (MMU, caches and alignment checks off, little endian).
const SCTLR_EL2_OFF: u64 = 0x30C5_0830;

extern "C" {
    /// Entry point for secondary cores (physical address, identity mapped).
    pub fn __pt_secondary_entry();
}

/// Address secondary cores should be released to.
pub fn secondary_entry_addr() -> usize {
    __pt_secondary_entry as *const () as usize
}

extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __kernel_end: u8;
    static __heap_start: u8;
    static __heap_end: u8;
    static __boot_stacks_top: u8;
}

/// `(start, end)` of the heap region reserved by the linker script.
pub fn heap_region() -> (usize, usize) {
    (core::ptr::addr_of!(__heap_start) as usize, core::ptr::addr_of!(__heap_end) as usize)
}

/// What the firmware passed to the boot core in x0: on the Pi, the
/// address of the device tree blob (0 if there was none).
pub fn firmware_dtb() -> usize {
    extern "C" {
        static __pt_boot_dtb: u64;
    }
    // SAFETY: written once by `_start` before any Rust code runs.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(__pt_boot_dtb)) as usize }
}

/// `(start, end)` of the kernel's code (`.text.boot`, `.vectors`, `.text`),
/// the only memory EL1 may execute (see [`super::mmu`]). Page aligned.
pub fn kernel_text() -> (usize, usize) {
    (core::ptr::addr_of!(__kernel_start) as usize, core::ptr::addr_of!(__text_end) as usize)
}

/// `(start, end)` of the kernel image including boot stacks and heap.
pub fn kernel_region() -> (usize, usize) {
    (core::ptr::addr_of!(__kernel_start) as usize, core::ptr::addr_of!(__kernel_end) as usize)
}

/// `(bottom, top)` of the boot stack of `cpu`.
pub fn boot_stack(cpu: usize) -> (usize, usize) {
    let top = core::ptr::addr_of!(__boot_stacks_top) as usize - cpu * BOOT_STACK_SIZE;
    (top - BOOT_STACK_SIZE, top)
}
