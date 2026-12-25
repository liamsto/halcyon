//! The stacks harts run on.
//!
//! Two stacks for each:
//! - one for its code
//! - one that its traps are handled on.
//! Traps can be handled when the stack of the code it interrupts is what went wrong.
//!
//! There's a guard page below each stack that [`mem::init`](crate::mem::init) leaves unmapped, so an
//! overflow is a page fault instead of a write into whatever comes before the stack. Until
//! paging is on nothing catches an overflow.

use crate::{cpu::MAX_CPUS, mem::PAGE_SIZE};
use core::{cell::UnsafeCell, mem::offset_of, ops::Range};

/// Size of the stack a hart runs on.
pub const STACK_SIZE: usize = 64 * 1024;
/// Size of the stack a hart handles traps on.
pub const TRAP_STACK_SIZE: usize = 16 * 1024;
const GUARD_SIZE: usize = PAGE_SIZE;

/// Size of the stacks of one hart, guard pages included.
pub const SLOT_SIZE: usize = size_of::<HartStacks>();
/// Offset of the initial stack pointer in the stacks of a hart.
pub const STACK_TOP: usize = offset_of!(HartStacks, stack) + STACK_SIZE;
/// Offset of the initial trap stack pointer in the stacks of a hart.
pub const TRAP_STACK_TOP: usize = offset_of!(HartStacks, trap_stack) + TRAP_STACK_SIZE;

/// The stacks of one hart, lowest address first. A stack grows DOWN, towards the guard before it.
#[repr(C, align(4096))]
struct HartStacks {
    guard: [u8; GUARD_SIZE],
    stack: [u8; STACK_SIZE],
    trap_guard: [u8; GUARD_SIZE],
    trap_stack: [u8; TRAP_STACK_SIZE],
}

// Guards can only be left unmapped as whole pages. ABI wants stack pointers 16-byte
// aligned.
const _: () = assert!(
    align_of::<HartStacks>() == PAGE_SIZE
        && SLOT_SIZE == 2 * GUARD_SIZE + STACK_SIZE + TRAP_STACK_SIZE
        && STACK_SIZE.is_multiple_of(PAGE_SIZE)
        && TRAP_STACK_SIZE.is_multiple_of(PAGE_SIZE)
        && STACK_TOP.is_multiple_of(16)
        && TRAP_STACK_TOP.is_multiple_of(16)
);

/// The stacks of every hart the kernel can run. `_start` gives each hart the next free
/// [`SLOT_SIZE`] bytes.
pub struct Stacks(UnsafeCell<[HartStacks; MAX_CPUS]>);

// SAFETY: Rust code never looks inside. A hart only uses the stacks `_start` gave it.
unsafe impl Sync for Stacks {}

/// Kept out of `.bss`, which the boot hart clears while it is already running on its stack.
#[unsafe(link_section = ".stacks")]
pub static STACKS: Stacks = Stacks(UnsafeCell::new(
    [const {
        HartStacks {
            guard: [0; GUARD_SIZE],
            stack: [0; STACK_SIZE],
            trap_guard: [0; GUARD_SIZE],
            trap_stack: [0; TRAP_STACK_SIZE],
        }
    }; MAX_CPUS],
));

/// What an address inside [`STACKS`] belongs to.
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Area {
    /// The guard page below a stack.
    Guard,
    Stack,
    /// The guard page below a trap stack.
    TrapGuard,
    TrapStack,
}

/// Returns the part of a hart's stacks that `addr` is in, if any.
pub(crate) fn area(addr: usize) -> Option<Area> {
    let offset = addr.checked_sub(STACKS.0.get().addr())?;
    if offset >= size_of::<Stacks>() {
        return None;
    }

    let offset = offset % SLOT_SIZE;
    Some(if offset < offset_of!(HartStacks, stack) {
        Area::Guard
    } else if offset < offset_of!(HartStacks, trap_guard) {
        Area::Stack
    } else if offset < offset_of!(HartStacks, trap_stack) {
        Area::TrapGuard
    } else {
        Area::TrapStack
    })
}

/// Returns `true` if `sp` is the stack pointer of code that runs on a trap stack, or that ran
/// off the end of one.
pub(crate) fn on_trap_stack(sp: usize) -> bool {
    // A stack pointer is the end of the free part of its stack. With nothing pushed that is
    // one past the stack itself, so the byte before it is what tells stacks apart.
    matches!(
        area(sp.wrapping_sub(1)),
        Some(Area::TrapGuard | Area::TrapStack)
    )
}

/// Returns the address range of every guard page, lowest first.
pub(crate) fn guards() -> impl Iterator<Item = Range<usize>> {
    let base = STACKS.0.get().addr();
    (0..MAX_CPUS).flat_map(move |slot| {
        let slot = base + slot * SLOT_SIZE;
        [
            offset_of!(HartStacks, guard),
            offset_of!(HartStacks, trap_guard),
        ]
        .map(|guard| slot + guard..slot + guard + GUARD_SIZE)
    })
}
