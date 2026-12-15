/*
 * Linker script: QEMU virt. RAM starts at 0x40000000; QEMU places the DTB at the start of RAM, so the image is linked 512 KiB in.
 *
 * Layout: .text.boot | .vectors | .text | (__text_end) .rodata | .data | .bss |
 *         boot stacks (one 64 KiB stack per core) | heap
 */
ENTRY(_start)

BOOT_STACK_SIZE = 0x10000;
MAX_CPUS = 4;
HEAP_SIZE = 64M;

SECTIONS
{
    . = 0x40080000;
    __kernel_start = .;

    .text.boot : { KEEP(*(.text.boot)) }

    .vectors ALIGN(2048) : { KEEP(*(.vectors)) }

    .text ALIGN(4096) : { *(.text .text.*) }

    /* The code ends here: EL1 may execute only __kernel_start..__text_end
     * (mapped read-only by BOOT_L3, see src/arch/mmu.rs), which must lie in
     * one 2 MiB block. */
    . = ALIGN(4096);
    __text_end = .;
    ASSERT(__text_end <= (__kernel_start & ~0x1FFFFF) + 0x200000, "kernel text crosses a 2 MiB block boundary")

    .rodata ALIGN(4096) : { *(.rodata .rodata.*) }

    .data ALIGN(4096) : { *(.data .data.*) }

    .bss ALIGN(4096) (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    .stacks ALIGN(4096) (NOLOAD) : {
        __boot_stacks_bottom = .;
        . += BOOT_STACK_SIZE * MAX_CPUS;
        __boot_stacks_top = .;
    }

    .heap ALIGN(4096) (NOLOAD) : {
        __heap_start = .;
        . += HEAP_SIZE;
        __heap_end = .;
    }

    __kernel_end = .;

    /DISCARD/ : {
        *(.comment)
        *(.gnu*)
        *(.note*)
        *(.eh_frame*)
        *(.ARM.*)
    }
}
