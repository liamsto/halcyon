//! Timer interrupts and the clock.
//!
//! Each hart has a `time` CSR that counts up at the same fixed rate + a timer that interrupts
//! the hart once the counter reaches a deadline. The deadline is set through the SBI. A hart keeps
//! its timer going by setting the next deadline each time the last one interrupts. One of these
//! interrupts is a tick.

use crate::{dtb, sbi, trap};
use core::{
    arch::asm,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Ticks per second on each hart.
const TICK_HZ: u64 = 100;

const NANOS_PER_SEC: u64 = 1_000_000_000;

// Relaxed everywhere: `FREQ` is written before the boot hart releases the secondaries, and
// `TICKS` is only a count.

/// How many times a second the `time` CSR counts up. Zero until [`init`] runs.
static FREQ: AtomicU64 = AtomicU64::new(0);

/// Ticks handled so far, on all harts together.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Set up clock and make the boot hart tick.
///
/// Call once on boot hart before any other hart calls [`init_hart`].
///
/// # Panics
/// Panics if the device tree has no `timebase-frequency`, if the counter is too slow for the
/// tick rate, or if the SBI can't set the timer.
pub fn init(info: &dtb::Info<'_>) {
    let freq = info
        .timebase_freq
        .expect("device tree has no timebase-frequency");
    assert!(
        freq >= TICK_HZ,
        "a {freq} Hz counter can't tick at {TICK_HZ} Hz"
    );
    FREQ.store(freq, Ordering::Relaxed);

    init_hart();
}

/// Sets up the current hart to tick.
///
/// # Panics
/// Panics if [`init`] hasn't run on the boot hart, or if the SBI can't set the timer.
pub fn init_hart() {
    // Firmware may have left an old deadline behind, so the hart gets a new one before it can
    // take the interrupt.
    arm();

    // SAFETY: Setting `sie.STIE` unmasks timer interrupts, which the trap handler passes to
    // `handle`.
    unsafe {
        asm!("csrs sie, {}", in(reg) 1usize << trap::S_TIMER, options(nostack));
    }
}

/// Returns the time on a clock that never goes back.
///
/// The clock starts at some point before the kernel does, usually when the machine powers on,
/// so only the difference between two readings says something.
///
/// # Panics
/// Panics if [`init`] hasn't run on the boot hart.
pub fn now() -> Duration {
    let freq = freq();
    let count = count();

    // 128 bits wide because a fast counter overflows 64 here.
    let nanos = u128::from(count % freq) * u128::from(NANOS_PER_SEC) / u128::from(freq);
    let nanos = u32::try_from(nanos).expect("less than a second is left after the whole seconds");
    Duration::new(count / freq, nanos)
}

/// Returns the ticks handled so far, on all harts together.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Handles the timer interrupt pending on the current hart.
pub(crate) fn handle() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    // The interrupt stays pending until the deadline moves.
    arm();
}

/// Makes the timer of the current hart interrupt one tick from now.
fn arm() {
    let deadline = count() + freq() / TICK_HZ;
    sbi::set_timer(deadline).unwrap_or_else(|err| panic!("SBI can't set the timer: {err}"));
}

fn freq() -> u64 {
    let freq = FREQ.load(Ordering::Relaxed);
    assert_ne!(freq, 0, "timer::init hasn't run on the boot hart");
    freq
}

/// Reads the `time` CSR.
fn count() -> u64 {
    let count: u64;
    // SAFETY: No side effects
    unsafe {
        asm!("rdtime {}", out(reg) count, options(nomem, nostack));
    }
    count
}
