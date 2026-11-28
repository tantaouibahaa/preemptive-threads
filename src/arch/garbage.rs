//! Garbage reset state (feature `garbage-reset`, a debug mode).
//!
//! On real hardware most system registers come out of reset UNKNOWN, and
//! RAM holds whatever it held. QEMU zeroes both, which hides code that
//! forgets to initialise something. With this feature every core, before
//! the real boot code runs, fills the EL1 (and, entered at EL2, the EL2)
//! registers the kernel is supposed to write with xorshift garbage, and
//! the boot core fills all RAM from `.bss` to the end of usable RAM (the
//! not-yet-cleared `.bss`, the boot stacks, the heap and every frame) with
//! a pattern. Only bits that would stop the stub itself from running are
//! kept sane (MMU, alignment checks and big-endian off, EL2 host mode off).
//!
//! The seed differs on every boot (counter, MPIDR); the boot core's is
//! printed as `[boot] garbage-reset seed ...`.

use core::arch::global_asm;

/// Fill pattern for RAM.
const RAM_PATTERN: u64 = 0xdead_beef_badc_0ffe;

/// SCTLR_ELx bits the stub keeps clear: M (0), A (1), SA (3), E0E (24), EE (25).
const SCTLR_KEEP_CLEAR: u64 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 24) | (1 << 25);
/// SCTLR_EL1 RES1 bits (ARMv8.0).
const SCTLR_EL1_RES1: u64 = (1 << 29) | (1 << 28) | (1 << 23) | (1 << 22) | (1 << 20) | (1 << 11);
/// SCTLR_EL2 RES1 bits (ARMv8.0, E2H = 0).
const SCTLR_EL2_RES1: u64 = 0x30C5_0830;
/// HCR_EL2 bits kept clear: TGE (27) and E2H (34) change what EL2 itself is.
const HCR_KEEP_CLEAR: u64 = (1 << 27) | (1 << 34);

/// Where the RAM fill stops (both boards export it).
const RAM_END: usize = crate::platform::memory_map::RAM_END;

global_asm!(
    r#"
.macro PT_RND
    eor     x10, x10, x10, lsl #13
    eor     x10, x10, x10, lsr #7
    eor     x10, x10, x10, lsl #17
.endm
.macro PT_GARBAGE reg
    PT_RND
    msr     \reg, x10
.endm

.section .text.boot, "ax"
// Fill system registers with garbage. Clobbers x9-x12; returns via x30.
.global __pt_garbage_regs
__pt_garbage_regs:
    mrs     x10, cntpct_el0
    mrs     x11, mpidr_el1
    eor     x10, x10, x11, lsl #40
    ldr     x11, =0x9e3779b97f4a7c15
    eor     x10, x10, x11
    // Only the boot core records its seed.
    mrs     x12, mpidr_el1
    tst     x12, #0xff
    b.ne    1f
    adrp    x11, __pt_garbage_seed
    str     x10, [x11, :lo12:__pt_garbage_seed]
1:
    mrs     x9, CurrentEL
    lsr     x9, x9, #2
    cmp     x9, #2
    b.hi    9f                      // EL3: not covered
    // --- EL1 and EL0 registers -------------------------------------------
    PT_RND
    ldr     x11, ={keep_clear}
    bic     x12, x10, x11
    ldr     x11, ={sctlr1_res1}
    orr     x12, x12, x11
    msr     sctlr_el1, x12
    PT_GARBAGE tcr_el1
    PT_GARBAGE mair_el1
    PT_GARBAGE amair_el1
    PT_GARBAGE ttbr0_el1
    PT_GARBAGE ttbr1_el1
    PT_GARBAGE vbar_el1
    PT_GARBAGE contextidr_el1
    PT_GARBAGE cpacr_el1
    PT_GARBAGE tpidr_el1
    PT_GARBAGE tpidr_el0
    PT_GARBAGE tpidrro_el0
    PT_GARBAGE cntkctl_el1
    PT_GARBAGE cntp_cval_el0
    PT_GARBAGE cntv_cval_el0
    PT_RND
    and     x12, x10, #3            // ENABLE and IMASK at random
    msr     cntp_ctl_el0, x12
    PT_RND
    and     x12, x10, #3
    msr     cntv_ctl_el0, x12
    PT_RND
    // MDSCR_EL1: garbage, but no software step (SS, bit 0) or monitor
    // debug (MDE, bit 15), which would fire before the kernel clears them.
    mov     x11, #((1 << 0) | (1 << 15))
    bic     x12, x10, x11
    msr     mdscr_el1, x12
    PT_GARBAGE pmuserenr_el0
    PT_GARBAGE sp_el0
    PT_GARBAGE elr_el1
    PT_GARBAGE spsr_el1
    PT_GARBAGE esr_el1
    PT_GARBAGE far_el1
    PT_GARBAGE par_el1
    cmp     x9, #2
    b.ne    9f
    // --- EL2 registers -----------------------------------------------------
    PT_RND
    ldr     x11, ={keep_clear}
    bic     x12, x10, x11
    ldr     x11, ={sctlr2_res1}
    orr     x12, x12, x11
    msr     sctlr_el2, x12
    PT_RND
    ldr     x11, ={hcr_keep_clear}
    bic     x12, x10, x11
    msr     hcr_el2, x12
    PT_GARBAGE cnthctl_el2
    PT_GARBAGE cntvoff_el2
    PT_GARBAGE cnthp_cval_el2
    PT_RND
    and     x12, x10, #3
    msr     cnthp_ctl_el2, x12
    PT_RND
    // MDCR_EL2: garbage except TDE (bit 8), which would route the debug
    // exceptions of this very code to EL2's (garbage) vector.
    bic     x12, x10, #(1 << 8)
    msr     mdcr_el2, x12
    PT_GARBAGE cptr_el2
    PT_GARBAGE hstr_el2
    PT_GARBAGE vttbr_el2
    PT_GARBAGE vtcr_el2
    PT_GARBAGE vpidr_el2
    PT_GARBAGE vmpidr_el2
    PT_GARBAGE tpidr_el2
    PT_GARBAGE vbar_el2
    PT_GARBAGE sp_el1
    PT_GARBAGE elr_el2
    PT_GARBAGE spsr_el2
    PT_GARBAGE esr_el2
    PT_GARBAGE far_el2
    PT_GARBAGE hpfar_el2
9:  isb
    ret

// Boot core: fill RAM from .bss to the end of usable RAM. Clobbers x9-x11.
.global __pt_garbage_ram
__pt_garbage_ram:
    adrp    x9, __bss_start
    add     x9, x9, :lo12:__bss_start
    ldr     x10, ={ram_end}
    ldr     x11, ={pattern}
1:  cmp     x9, x10
    b.hs    2f
    stp     x11, x11, [x9], #16
    b       1b
2:  dsb     sy
    ret
.ltorg

.section .data
.balign 8
.global __pt_garbage_seed
__pt_garbage_seed:
    .quad 0
"#,
    keep_clear = const SCTLR_KEEP_CLEAR,
    sctlr1_res1 = const SCTLR_EL1_RES1,
    sctlr2_res1 = const SCTLR_EL2_RES1,
    hcr_keep_clear = const HCR_KEEP_CLEAR,
    ram_end = const RAM_END,
    pattern = const RAM_PATTERN,
);

/// The boot core's garbage seed (0 before the stub ran).
pub fn seed() -> u64 {
    extern "C" {
        static __pt_garbage_seed: u64;
    }
    // SAFETY: written once by the stub before any Rust code runs.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(__pt_garbage_seed)) }
}
