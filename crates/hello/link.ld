/* Linker script for native 64-bit CP/M programs.
 *
 * Programs are flat binaries loaded at 0x400000 (PROGRAM_LOAD_ADDR).
 * The kernel jumps to _start (the cpm64-sys entry point) with RBX set
 * to the BDOS entry address and RSP set to the top of a fresh stack.
 */

ENTRY(_start)

SECTIONS {
    /* Programs link at 0x400100: 0x400000..0x400100 is the "zero page"
     * (command tail at 0x400080, the default DMA), like CP/M's page 0. */
    . = 0x400100;

    .text : {
        /* _start must be first: the kernel jumps to the load address. */
        KEEP(*(.text._start))
        *(.text)
        *(.text.*)
    }

    .rodata : {
        *(.rodata)
        *(.rodata.*)
    }

    .data : {
        *(.data)
        *(.data.*)
    }

    .bss : {
        *(.bss)
        *(.bss.*)
        *(COMMON)
    }
}
