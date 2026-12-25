/*
 * Operands in braces get filled by global_asm!
 */

.section .data.boot
.balign 8
.global __boot_stack_next
__boot_stack_next:
    .dword 0

.section .text.entry
.balign 4
.global _start
.type _start, @function

_start:
    /*
     *   satp = 0
     *   sstatus.SIE = 0
     *   a0 = hartid
     *   a1 = opaque
     *   other regs undefined
     */
    .option push
    .option norelax
    la gp, __global_pointer$
    .option pop

    /*
     * tp holds the per-hart state pointer. Zero it so use before init_current_cpu is caught.
     */
    mv tp, zero

    /*
     * HSM-started harts should already have SIE cleared, but this makes sure it happens anw
     */
    csrw sie, zero
    csrci sstatus, 2

    /*
     * Allocate a slot of stacks by arrival order
     * t2 receives the old value of __boot_stack_next
     */
    la      t0, __boot_stack_next
    li      t1, 1
    amoadd.d.aq t2, t1, (t0)

    li      t3, {MAX_CPUS}
    bgeu    t2, t3, .Lno_stack

    /* t0 = start of this hart's slot */
    li      t1, {SLOT_SIZE}
    mul     t2, t2, t1
    la      t0, {stacks}
    add     t0, t0, t2

    li      t1, {STACK_TOP}
    add     sp, t0, t1

    /* entry takes the top of the trap stack as its third argument */
    li      t1, {TRAP_STACK_TOP}
    add     a2, t0, t1

    tail    entry

.Lno_stack:
    wfi
    j       .Lno_stack

.size _start, . - _start
