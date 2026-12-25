//! Platform-level interrupt controller (PLIC).
//!
//! The PLIC will collect device interrupts and raises them on harts as external interrupts.
//! Each device interrupt has a source ID, which starts at 1. Each hart has a context in the PLIC with
//! a set of enabled sources.
//!
//! [PLIC spec](https://github.com/riscv/riscv-plic-spec)

use crate::{
    cpu::{self, MAX_CPUS},
    dtb,
    mem::{self, PhysAddr},
    sync::Spinlock,
    trap,
};
use core::{arch::asm, ptr};

/// Number of source IDs a PLIC has room for, including the unused ID 0.
const MAX_SOURCES: usize = 1024;

/// The priority of source `n` is at `PRIORITY + 4 * n`.
const PRIORITY: usize = 0x0;
/// The enable bits of context `n` start at `ENABLE + ENABLE_SIZE * n`, one bit per source.
const ENABLE: usize = 0x2000;
const ENABLE_SIZE: usize = 0x80;
/// The other registers of context `n` start at `CONTEXT + CONTEXT_SIZE * n`.
const CONTEXT: usize = 0x20_0000;
const CONTEXT_SIZE: usize = 0x1000;
const CONTEXT_THRESHOLD: usize = 0x0;
const CONTEXT_CLAIM: usize = 0x4;

/// Called with the source ID when a source interrupts.
///
/// Runs inside the trap handler, with interrupts disabled.
pub type Handler = fn(irq: u32);

/// `None` until [`init`] runs.
static PLIC: Spinlock<Option<Plic>> = Spinlock::new(None);

struct Plic {
    /// Address the registers are mapped at.
    base: usize,
    /// Highest source ID.
    sources: u32,
    contexts: [Option<Context>; MAX_CPUS],
}

/// The context that raises supervisor external interrupts on a hart.
#[derive(Copy, Clone)]
struct Context {
    hart: usize,
    id: usize,
}

/// Handlers by source ID.
static HANDLERS: Spinlock<[Option<Handler>; MAX_SOURCES]> = Spinlock::new([None; MAX_SOURCES]);

/// The PLIC registers, as used by the current hart.
#[derive(Copy, Clone)]
struct Regs {
    base: usize,
    /// Supervisor context of the current hart.
    context: usize,
    sources: u32,
}

impl Regs {
    /// # Panics
    /// Panics if [`init`] hasn't run, or if the PLIC has no supervisor context for this hart.
    fn current() -> Self {
        let hart = cpu::hart_id();
        let plic = PLIC.lock();
        let plic = plic
            .as_ref()
            .expect("plic::init hasn't run on the boot hart");
        let context = plic
            .contexts
            .iter()
            .flatten()
            .find(|context| context.hart == hart)
            .unwrap_or_else(|| panic!("PLIC has no supervisor context for hart {hart}"));

        Self {
            base: plic.base,
            context: context.id,
            sources: plic.sources,
        }
    }

    /// Returns the offset of the enable bits that include `irq`.
    const fn enable(self, irq: u32) -> usize {
        ENABLE + ENABLE_SIZE * self.context + 4 * (irq as usize / 32)
    }

    const fn threshold(self) -> usize {
        CONTEXT + CONTEXT_SIZE * self.context + CONTEXT_THRESHOLD
    }

    const fn claim(self) -> usize {
        CONTEXT + CONTEXT_SIZE * self.context + CONTEXT_CLAIM
    }

    fn read(self, offset: usize) -> u32 {
        // SAFETY: `init` checks the registers of this context are inside the PLIC, which
        // was mapped w/ `mem::init`. Callers only pass offsets of those registers.
        unsafe { ptr::read_volatile((self.base + offset) as *const u32) }
    }

    fn write(self, offset: usize, value: u32) {
        // SAFETY: Same as `read`.
        unsafe { ptr::write_volatile((self.base + offset) as *mut u32, value) }
    }
}

/// Sets up the PLIC, and the boot hart to take interrupts from it.
///
/// Every source starts out disabled.
///
/// # Safety
/// - Must be called once, on the boot hart, after [`mem::init`] returned for the same `info`.
/// - `info` must describe this machine.
///
/// # Panics
/// Panics if the device tree has no PLIC, or if the PLIC has no supervisor context for the boot
/// hart.
pub unsafe fn init(info: &dtb::Info<'_>) {
    let node = info.plic.as_ref().expect("device tree has no PLIC");
    assert!(
        (node.sources as usize) < MAX_SOURCES,
        "PLIC can't have {} sources",
        node.sources
    );
    let reg = mem::addr_range(&node.reg);

    let mut plic = Plic {
        base: PhysAddr::new(reg.start).as_ptr::<u8>().addr(),
        sources: node.sources,
        contexts: [None; MAX_CPUS],
    };
    for (context, &hart) in plic.contexts.iter_mut().zip(info.harts()) {
        let Some(id) = info.plic_context(hart) else {
            continue;
        };
        let id = id as usize;
        assert!(
            CONTEXT + (id + 1) * CONTEXT_SIZE <= reg.len(),
            "PLIC context {id} is outside the PLIC"
        );
        *context = Some(Context { hart, id });
    }
    *PLIC.lock() = Some(plic);

    // Sources with priority 0 never interrupt. Giving all of them the same priority leaves it to
    // the enable bits alone.
    let regs = Regs::current();
    for irq in 1..=regs.sources {
        regs.write(PRIORITY + 4 * irq as usize, 1);
    }

    init_hart();
}

/// Sets up the current hart to take interrupts from the PLIC.
///
/// # Panics
/// Panics if [`init`] hasn't run on the boot hart, or if the PLIC has no supervisor context for
/// this hart.
pub fn init_hart() {
    let regs = Regs::current();

    // Firmware may have left sources enabled.
    for irq in (0..=regs.sources).step_by(32) {
        regs.write(regs.enable(irq), 0);
    }
    // Let every priority through.
    regs.write(regs.threshold(), 0);

    // SAFETY: Setting `sie.SEIE` unmasks external interrupts, which the trap handler passes to
    // `handle`.
    unsafe {
        asm!("csrs sie, {}", in(reg) 1usize << trap::S_EXTERNAL, options(nostack));
    }
}

/// Enables source `irq` on the current hart. `handler` gets called on this hart whenever the
/// source interrupts.
///
/// # Panics
/// Panics if the PLIC has no source `irq`, if the source already has a handler, if [`init`] hasn't
/// run, or if the PLIC has no supervisor context for this hart.
pub fn enable(irq: u32, handler: Handler) {
    let regs = Regs::current();
    assert!(
        (1..=regs.sources).contains(&irq),
        "PLIC has no source {irq}"
    );

    let mut handlers = HANDLERS.lock();
    let slot = &mut handlers[irq as usize];
    assert!(slot.is_none(), "PLIC source {irq} already has a handler");
    *slot = Some(handler);

    // Only this hart writes the enable bits of its context, and holding the lock keeps its
    // interrupts off, so nothing changes the bits between the read and the write.
    let enable = regs.enable(irq);
    regs.write(enable, regs.read(enable) | 1 << (irq % 32));
}

/// Handles the external interrupts pending on the current hart.
pub(crate) fn handle() {
    let regs = Regs::current();

    loop {
        // Claiming takes the pending source with the highest priority, or 0 if another hart
        // claimed everything first.
        let irq = regs.read(regs.claim());
        if irq == 0 {
            break;
        }

        let handler = HANDLERS.lock().get(irq as usize).copied().flatten();
        let Some(handler) = handler else {
            panic!("PLIC source {irq} interrupted without a handler");
        };
        handler(irq);

        // The source can't interrupt again until its claim is completed.
        regs.write(regs.claim(), irq);
    }
}
