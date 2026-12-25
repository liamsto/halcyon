/*
 * Operands in braces get filled by global_asm!
 * The frame is a TrapFrame: xN lives at 8 * N.
 */

.section .text.trap
/* stvec keeps the trap mode in its low two bits, so we need 4-byte alignment */
.balign 4
.global trap_entry
.type trap_entry, @function

trap_entry:
    /*
     * sscratch holds the top of this hart's trap stack. Swapping it with sp gets a stack that
     * works whatever state the interrupted one is in, without a register to spare.
     */
    csrrw   sp, sscratch, sp
    addi    sp, sp, -{FRAME_SIZE}

    sd      zero, 0(sp)
    sd      ra, 8(sp)
    /* sp is stored below, once t0 is free to fetch its original value */
    sd      gp, 24(sp)
    sd      tp, 32(sp)
    sd      t0, 40(sp)
    sd      t1, 48(sp)
    sd      t2, 56(sp)
    sd      s0, 64(sp)
    sd      s1, 72(sp)
    sd      a0, 80(sp)
    sd      a1, 88(sp)
    sd      a2, 96(sp)
    sd      a3, 104(sp)
    sd      a4, 112(sp)
    sd      a5, 120(sp)
    sd      a6, 128(sp)
    sd      a7, 136(sp)
    sd      s2, 144(sp)
    sd      s3, 152(sp)
    sd      s4, 160(sp)
    sd      s5, 168(sp)
    sd      s6, 176(sp)
    sd      s7, 184(sp)
    sd      s8, 192(sp)
    sd      s9, 200(sp)
    sd      s10, 208(sp)
    sd      s11, 216(sp)
    sd      t3, 224(sp)
    sd      t4, 232(sp)
    sd      t5, 240(sp)
    sd      t6, 248(sp)

    /*
     * The interrupted sp comes back out of sscratch, which gets the top of the trap stack
     * again for the next trap.
     */
    addi    t0, sp, {FRAME_SIZE}
    csrrw   t0, sscratch, t0
    sd      t0, 16(sp)

    /*
     * A trap taken inside the handler overwrites these, so they are part of the frame
     */
    csrr    t0, sstatus
    sd      t0, {FRAME_SSTATUS}(sp)
    csrr    t0, sepc
    sd      t0, {FRAME_SEPC}(sp)

    mv      a0, sp
    call    {handler}

    ld      t0, {FRAME_SSTATUS}(sp)
    csrw    sstatus, t0
    ld      t0, {FRAME_SEPC}(sp)
    csrw    sepc, t0

    ld      ra, 8(sp)
    ld      gp, 24(sp)
    ld      tp, 32(sp)
    ld      t0, 40(sp)
    ld      t1, 48(sp)
    ld      t2, 56(sp)
    ld      s0, 64(sp)
    ld      s1, 72(sp)
    ld      a0, 80(sp)
    ld      a1, 88(sp)
    ld      a2, 96(sp)
    ld      a3, 104(sp)
    ld      a4, 112(sp)
    ld      a5, 120(sp)
    ld      a6, 128(sp)
    ld      a7, 136(sp)
    ld      s2, 144(sp)
    ld      s3, 152(sp)
    ld      s4, 160(sp)
    ld      s5, 168(sp)
    ld      s6, 176(sp)
    ld      s7, 184(sp)
    ld      s8, 192(sp)
    ld      s9, 200(sp)
    ld      s10, 208(sp)
    ld      s11, 216(sp)
    ld      t3, 224(sp)
    ld      t4, 232(sp)
    ld      t5, 240(sp)
    ld      t6, 248(sp)
    /* sp goes last, every load above is relative to it. This leaves the trap stack empty. */
    ld      sp, 16(sp)

    sret

.size trap_entry, . - trap_entry
