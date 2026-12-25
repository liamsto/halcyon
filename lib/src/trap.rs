//! Trap handling.

use crate::{
    plic,
    stack::{self, Area},
    timer,
};
use core::{
    arch::{asm, global_asm},
    fmt,
    mem::{offset_of, size_of},
};

const SCAUSE_INTERRUPT: usize = 1 << (usize::BITS - 1);

/// Number of the supervisor timer interrupt in `scause`, `sie` and `sip`.
pub(crate) const S_TIMER: usize = 5;
/// Number of the supervisor external interrupt in `scause`, `sie` and `sip`.
pub(crate) const S_EXTERNAL: usize = 9;

const LOAD_PAGE_FAULT: usize = 13;
const STORE_PAGE_FAULT: usize = 15;

/// `x2` is the stack pointer.
const REG_SP: usize = 2;

/// ABI names of `x0` through `x31`.
const REG_NAMES: [&str; 32] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4",
    "a5", "a6", "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4",
    "t5", "t6",
];

global_asm!(
    include_str!("asm/trap.s"),
    FRAME_SIZE = const size_of::<TrapFrame>(),
    FRAME_SSTATUS = const offset_of!(TrapFrame, sstatus),
    FRAME_SEPC = const offset_of!(TrapFrame, sepc),
    handler = sym handle,
);

unsafe extern "C" {
    fn trap_entry();
}

/// State of the interrupted code, saved on the trap stack by `trap_entry`.
#[repr(C)]
struct TrapFrame {
    /// `regs[n]` holds `xn`.
    regs: [usize; 32],
    sstatus: usize,
    sepc: usize,
}

// `trap_entry` stores `xn` at `8 * n` and must keep `sp` 16-byte aligned for the call to `handle`.
const _: () = assert!(
    offset_of!(TrapFrame, regs) == 0
        && size_of::<usize>() == 8
        && size_of::<TrapFrame>().is_multiple_of(16)
);

impl fmt::Display for TrapFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sepc={:#018x} sstatus={:#018x}", self.sepc, self.sstatus)?;

        // `x0` is always zero.
        let regs = REG_NAMES.iter().zip(&self.regs).skip(1);
        for (i, (name, value)) in regs.enumerate() {
            f.write_str(if i % 4 == 0 { "\n" } else { "  " })?;
            write!(f, "{name:>3}={value:#018x}")?;
        }
        Ok(())
    }
}

/// Installs the trap vector on the current hart.
///
/// `stvec` is per-hart, so every hart must call this. Until it does, a trap on that hart jumps to
/// whatever address the firmware left behind.
///
/// Traps are handled on the stack that ends at `stack_top`. Every trap starts at its top. A
/// trap taken while another one is handled overwrites the state of that one, so it always
/// panics.
///
/// # Safety
/// `stack_top` must be the 16-byte aligned end of a writable stack that stays mapped and that
/// only the traps of this hart use, like the trap stacks in [`stack`].
pub unsafe fn init(stack_top: usize) {
    let entry = (trap_entry as *const ()).addr();

    // SAFETY: `trap_entry` handles every trap taken from S-mode, on the stack it finds in
    // `sscratch`, which is in place before `stvec` points to it. It's 4-byte aligned, which
    // leaves the mode bits of `stvec` as zeros and picks direct mode.
    unsafe {
        asm!(
            "csrw sscratch, {stack_top}",
            "csrw stvec, {entry}",
            stack_top = in(reg) stack_top,
            entry = in(reg) entry,
            options(nomem, nostack),
        );
    }
}

/// Handles a trap. Returning resumes the interrupted code with the state in `frame`.
extern "C" fn handle(frame: &TrapFrame) {
    let scause: usize;
    let stval: usize;
    // SAFETY: Reading `scause` and `stval` has no side effects.
    unsafe {
        asm!("csrr {}, scause", out(reg) scause, options(nomem, nostack));
        asm!("csrr {}, stval", out(reg) stval, options(nomem, nostack));
    }

    let code = scause & !SCAUSE_INTERRUPT;
    // This frame took the place of the one that the interrupted handler would return with.
    let nested = stack::on_trap_stack(frame.regs[REG_SP]);

    if scause & SCAUSE_INTERRUPT != 0 {
        assert!(!nested, "interrupt {code} while handling a trap\n{frame}");
        match code {
            S_TIMER => timer::handle(),
            S_EXTERNAL => plic::handle(),
            // No other interrupts enabled yet
            _ => panic!("unexpected interrupt {code}\n{frame}"),
        }
        return;
    }

    // Guard pages are never mapped, so a page fault on one is a stack that ran out.
    let page_fault = matches!(code, LOAD_PAGE_FAULT | STORE_PAGE_FAULT);
    let name = match stack::area(stval) {
        Some(Area::Guard) if page_fault => "stack overflow",
        Some(Area::TrapGuard) if page_fault => "trap stack overflow",
        _ => exception_name(code),
    };
    let nested = if nested { " while handling a trap" } else { "" };
    panic!("{name} (exception {code}){nested}, stval={stval:#x}\n{frame}");
}

fn exception_name(code: usize) -> &'static str {
    match code {
        0 => "instruction address misaligned",
        1 => "instruction access fault",
        2 => "illegal instruction",
        3 => "breakpoint",
        4 => "load address misaligned",
        5 => "load access fault",
        6 => "store address misaligned",
        7 => "store access fault",
        8 => "environment call from U-mode",
        12 => "instruction page fault",
        LOAD_PAGE_FAULT => "load page fault",
        STORE_PAGE_FAULT => "store page fault",
        _ => "unknown exception",
    }
}
