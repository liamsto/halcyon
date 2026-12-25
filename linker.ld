OUTPUT_ARCH(riscv)
ENTRY(_start)

BASE_ADDRESS = 0x80200000;

SECTIONS
{
  . = BASE_ADDRESS;
  __kernel_start = .;

  .text : {
    KEEP(*(.text.entry))
    *(.text .text.*)
  }

  /* Page align whatever gets different page permissions. */
  . = ALIGN(4096);
  __text_end = .;

  .rodata : {
    *(.srodata .srodata.*)
    *(.rodata .rodata.*)
  }

  . = ALIGN(4096);
  __rodata_end = .;

  .data : {
    PROVIDE(__global_pointer$ = . + 0x800);

    KEEP(*(.data.boot))
    *(.sdata .sdata.*)
    *(.data .data.*)
  }

  . = ALIGN(16);
  .bss (NOLOAD) : {
    __bss_start = .;
    *(.sbss .sbss.*)
    *(.bss .bss.*)
    *(COMMON)
    . = ALIGN(16);
    __bss_end = .;
  }

  /*
   * The stacks of every hart, laid out by lib/src/stack.rs. They stay out of .bss because the
   * boot hart clears that while it runs on one of them.
   */
  . = ALIGN(4096);
  .stacks (NOLOAD) : {
    KEEP(*(.stacks))
  }

  . = ALIGN(4096);
  __kernel_end = .;
}
