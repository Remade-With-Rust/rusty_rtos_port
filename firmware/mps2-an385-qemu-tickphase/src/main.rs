//! Tickless idle against a wall clock, Cortex-M3.
//!
//! `mps2-an385-qemu-tickless` gates the schedule and the count of ticks, and
//! has no other interrupt source, so it cannot see a clock that runs slow. This
//! one can: a free-running timer says how much time passed, a second one wakes
//! the core in the middle of ticks, and the ticks the port reports plus the ones
//! the handler counted must add up to it.
//!
//! No kernel: the port's tick and its sleep, and nothing else.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use cortex_m::peripheral::NVIC;
use cortex_m_rt::{entry, exception};
use cortex_m_semihosting::{debug, hprintln};
use panic_semihosting as _;
use rusty_rtos_port_cortex_m::{start_tick, stop_tick, suppress_ticks_and_sleep};

/// One tick, in cycles of the clock both the core and the timers run on.
const PER_TICK: u32 = 25_000;
/// The CMSDK timers: CTRL, VALUE, RELOAD, INTCLEAR.
const T0: *mut u32 = 0x4000_0000 as *mut u32;
const T1: *mut u32 = 0x4000_1000 as *mut u32;
const T1_IRQ: Irq = Irq(9);

#[derive(Clone, Copy)]
struct Irq(u16);
// SAFETY: a fixed interrupt line of this board.
unsafe impl cortex_m::interrupt::InterruptNumber for Irq {
    fn number(self) -> u16 {
        self.0
    }
}

static TICKS: AtomicU32 = AtomicU32::new(0);

#[exception]
fn SysTick() {
    TICKS.fetch_add(1, Relaxed);
}

/// Cycles since the program began, counting up.
fn now() -> u32 {
    // SAFETY: a mapped device register.
    u32::MAX - unsafe { T0.add(1).read_volatile() }
}

/// Interrupt once, `cycles` from now. Taken only if the core is unmasked.
fn wake_in(cycles: u32) {
    // SAFETY: this program owns the timer.
    unsafe {
        T1.write_volatile(0);
        T1.add(3).write_volatile(1);
        T1.add(2).write_volatile(cycles);
        T1.add(1).write_volatile(cycles);
        T1.write_volatile(0b1001);
    }
}
fn cancel_wake() {
    // SAFETY: as above.
    unsafe {
        T1.write_volatile(0);
        T1.add(3).write_volatile(1);
    }
    NVIC::unpend(T1_IRQ);
}

/// Sleep as the kernel does, masked, and count what the port reports.
fn sleep(ticks: u64) -> u64 {
    cortex_m::interrupt::free(|_| {
        let slept = suppress_ticks_and_sleep(ticks);
        TICKS.fetch_add(slept as u32, Relaxed);
        cancel_wake();
        slept
    })
}

/// Compare the ticks counted since `(from, ticks)` with the wall clock.
fn check(name: &str, from: u32, ticks: u32) -> bool {
    let wall = now().wrapping_sub(from);
    let counted = TICKS.load(Relaxed).wrapping_sub(ticks);
    let want = wall / PER_TICK;
    // One for each end, and a part in a thousand for the instructions in which
    // the counter is stopped.
    let ok = want.abs_diff(counted) <= 1 + want / 1000;
    hprintln!("{} ticks wall={} counted={} {}", name, want, counted, ok);
    ok
}

#[entry]
fn main() -> ! {
    // SAFETY: the timer is ours; full range, enabled, no interrupt.
    unsafe {
        T0.add(2).write_volatile(u32::MAX);
        T0.add(1).write_volatile(u32::MAX);
        T0.write_volatile(1);
        NVIC::unmask(T1_IRQ);
    }
    let mut ok = true;

    // Woken a third of the way into a tick, over and over.
    start_tick(PER_TICK - 1);
    let (from, ticks) = (now(), TICKS.load(Relaxed));
    for _ in 0..600 {
        wake_in(PER_TICK / 3);
        sleep(10);
    }
    ok &= check("early wakes ", from, ticks);

    // Woken after two and a bit.
    let (from, ticks) = (now(), TICKS.load(Relaxed));
    for _ in 0..200 {
        wake_in(PER_TICK * 2 + PER_TICK / 7);
        sleep(10);
    }
    ok &= check("late wakes  ", from, ticks);

    // Slept to the end, each from somewhere inside a tick.
    let (from, ticks) = (now(), TICKS.load(Relaxed));
    for i in 0..200 {
        cortex_m::asm::delay(1_000 + i * 50);
        sleep(5);
    }
    ok &= check("full windows", from, ticks);

    // Ordinary ticks were taken and none is owed: this must sleep, not decline.
    let t = TICKS.load(Relaxed);
    while TICKS.load(Relaxed).wrapping_sub(t) < 3 {}
    cortex_m::asm::delay(PER_TICK / 4);
    let slept = sleep(10);
    hprintln!("first sleep after ordinary ticks = {} (10)", slept);
    ok &= slept == 10;

    stop_tick();
    hprintln!("RESULT: {}", if ok { "PASS" } else { "FAIL" });
    debug::exit(if ok { debug::EXIT_SUCCESS } else { debug::EXIT_FAILURE });
    loop {}
}
