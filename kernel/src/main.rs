#![no_main]
#![no_std]

extern crate alloc;

use core::{
    arch::global_asm,
    hint::spin_loop,
    panic::PanicInfo,
    ptr::addr_of_mut,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use lib::{
    cpu::{self, MAX_CPUS, init_current_cpu},
    dtb,
    mem::{self, PhysAddr},
    plic, println,
    sbi::{self, ResetReason, ResetType},
    stack::{self, STACKS},
    timer, trap,
};

const NO_HART: usize = usize::MAX;
const BOOT_NOT_READY: usize = 0;
const BOOT_READY: usize = 1;

/// How long the boot hart waits for the other harts to come online.
const START_TIMEOUT: Duration = Duration::from_secs(1);

#[unsafe(link_section = ".data.boot")]
static BOOT_HART: AtomicUsize = AtomicUsize::new(NO_HART);
#[unsafe(link_section = ".data.boot")]
static BOOT_STATE: AtomicUsize = AtomicUsize::new(BOOT_NOT_READY);

/// Harts that finished setting themselves up, the boot hart included.
static ONLINE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    static mut __bss_start: u8;
    static mut __bss_end: u8;

    // Where every hart enters the kernel, in `asm/boot.s`.
    fn _start();
}

global_asm!(
    include_str!("asm/boot.s"),
    MAX_CPUS = const MAX_CPUS,
    SLOT_SIZE = const stack::SLOT_SIZE,
    STACK_TOP = const stack::STACK_TOP,
    TRAP_STACK_TOP = const stack::TRAP_STACK_TOP,
    stacks = sym STACKS,
);

/// Where `_start` sends every hart, with `opaque` being the address of the device tree and
/// `trap_stack` the top of the hart's trap stack.
#[unsafe(no_mangle)]
pub extern "C" fn entry(hart_id: usize, opaque: usize, trap_stack: usize) -> ! {
    // stvec is per-hart, so secondaries need this too. It comes first so a fault anywhere later
    // in boot gets reported.
    // SAFETY: `_start` gave this hart its own stacks, and `trap_stack` is the top of the one
    // set aside for traps.
    unsafe { trap::init(trap_stack) };

    let boot = is_boot_hart(hart_id);

    if boot {
        clear_bss();

        unsafe { init_current_cpu(hart_id) };

        // Everything global gets set up here, before any secondary is released.

        let dtb = PhysAddr::new(opaque).as_ptr();
        let boot_info = unsafe { dtb::parse(dtb) }.unwrap_or_else(|err| {
            panic!("failed to parse DTB at {opaque:#x}: {err:?}");
        });

        // SAFETY: This is the boot hart, we've got per-hart state set up, and the secondaries
        // have to wait until `BOOT_READY` gets set. Until now the kernel has only used its own image.
        unsafe { mem::init(&boot_info) };

        // SAFETY: This is the boot hart, we just used`mem::init` to map the PLIC
        unsafe { plic::init(&boot_info) };

        timer::init(&boot_info);

        BOOT_STATE.store(BOOT_READY, Ordering::Release);
        ONLINE.fetch_add(1, Ordering::Relaxed);

        start_secondaries(&boot_info, hart_id, opaque);

        // SAFETY: `trap::init` gets installed by the trap vector, and won't hold a lock
        unsafe { cpu::enable_interrupts() };

        kmain(hart_id, &boot_info)
    } else {
        while BOOT_STATE.load(Ordering::Acquire) != BOOT_READY {
            spin_loop();
        }

        unsafe { init_current_cpu(hart_id) };

        // SAFETY: The boot hart sets `BOOT_READY` after `mem::init` returns.
        unsafe { mem::init_hart() };

        plic::init_hart();
        timer::init_hart();

        // SAFETY: same as previous call
        unsafe { cpu::enable_interrupts() };

        ONLINE.fetch_add(1, Ordering::Relaxed);

        secondary_main(hart_id, opaque)
    }
}

/// Get every other hart running and wait for them to be online.
///
/// A hart that fails to start or doesn't come online in time is reported and left out.
fn start_secondaries(boot_info: &dtb::Info<'_>, boot_hart: usize, opaque: usize) {
    // Firmware starts a hart before paging is ready, so we need to know where `_start` actually is.
    let start = mem::phys_addr(_start as *const ()).expect("the kernel image is mapped");

    // The boot hart is online already.
    let mut expected = 1;
    for &hart in boot_info.harts() {
        if hart == boot_hart {
            continue;
        }

        // SAFETY: `_start` just needs the hart ID in `a0`, every hart gets its own stacks.
        match unsafe { sbi::hart_start(hart, start, opaque) } {
            Ok(()) => {}
            // The hart is in `_start` already. Firmware that can't keep harts stopped drops all
            // of them there at once.
            Err(sbi::Error::AlreadyAvailable | sbi::Error::NotSupported) => {}
            Err(err) => {
                println!("hart {hart} failed to start: {err}");
                continue;
            }
        }
        expected += 1;
    }

    let deadline = timer::now() + START_TIMEOUT;
    while ONLINE.load(Ordering::Relaxed) < expected {
        if timer::now() >= deadline {
            println!(
                "only {} of {expected} started harts came online",
                ONLINE.load(Ordering::Relaxed)
            );
            break;
        }
        spin_loop();
    }
}

fn kmain(_hart_id: usize, boot_info: &dtb::Info<'_>) -> ! {
    // do kernel stuff
    println!("\u{1B}[{}m[Halcyon - Boot Complete]\u{1B}[0m", 32);
    println!("Harts online: {}", ONLINE.load(Ordering::Relaxed));

    if let Some(freq) = boot_info.timebase_freq {
        println!("Timebase frequency: {} Hz", freq);
    }

    // Boot done before first tick, waiting for one shows the timer interrupts
    while timer::ticks() == 0 {
        cpu::wait_for_interrupt();
    }
    println!("Timer ticks: {}", timer::ticks());

    println!("Hello from RISC-V and the SBI!");
    let err = sbi::system_reset(ResetType::SHUTDOWN, ResetReason::NO_REASON);
    panic!("shutdown failed: {err}");
}

// is this the boot hart? If not, we shouldn't clear BSS.
fn is_boot_hart(hart_id: usize) -> bool {
    match BOOT_HART.compare_exchange(NO_HART, hart_id, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => true,
        Err(existing) => existing == hart_id,
    }
}

fn secondary_main(_hart_id: usize, _opaque: usize) -> ! {
    // Nothing to run yet. The hart keeps taking its interrupts, which `cpu::halt` would mask.
    loop {
        cpu::wait_for_interrupt();
    }
}

fn clear_bss() {
    unsafe {
        let mut bss = addr_of_mut!(__bss_start);
        let end = addr_of_mut!(__bss_end);

        while bss < end {
            bss.write_volatile(0);
            bss = bss.add(1);
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    if let Some(loc) = info.location() {
        println!(
            "panic in file {}, line {}: {}",
            loc.file(),
            loc.line(),
            info.message()
        )
    }
    let err = sbi::system_reset(ResetType::SHUTDOWN, ResetReason::SYSTEM_FAILURE);
    println!("shutdown failed: {err}");
    cpu::halt()
}
