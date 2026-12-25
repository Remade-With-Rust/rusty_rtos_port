//! The Cortex-M port as exact instruction rows.
//!
//! Every row runs as a TASK, on the process stack, entered through the port's
//! own `start_first_task`, so the switch rows are real PendSVs between two
//! task stacks. Two shapes a vein, as in `bench/rv32-ir`.
#![no_std]
#![no_main]
use core::cell::UnsafeCell;
use core::hint::black_box;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use cortex_m_rt::{entry, exception};
use cortex_m_semihosting::{debug, hprintln};
use panic_halt as _;
use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;
use rusty_rtos_port_cortex_m::{
    init_stack, pend_switch, set_scheduler, start_first_task, suppress_ticks_and_sleep, tick,
    CortexMPort, CURRENT_SP_SLOT,
};

const H0: u32 = 0x811c_9dc5;
const N: u32 = 2_000;
fn fold(h: u32, v: u32) -> u32 {
    (h ^ v).wrapping_mul(0x0100_0193)
}

/// CMSDK timer 0: 25 MHz, counting down.
const T0: *mut u32 = 0x4000_0000 as *mut u32;
#[inline(always)]
fn now() -> u32 {
    // SAFETY: a mapped device register on this board.
    unsafe { T0.add(1).read_volatile() }
}
/// Ticks to instructions: 25.6 a piece, rounded to the nearest.
fn instructions(ticks: u32) -> u32 {
    ((u64::from(ticks) * 10 + 128) / 256) as u32
}
#[inline(never)]
fn row(name: &str, mut work: impl FnMut() -> u32) {
    let a = now();
    let anchor = black_box(work());
    let b = now();
    hprintln!("ROW {} ir={} anchor={:#x}", name, instructions(a.wrapping_sub(b)), anchor);
}

const WORDS: usize = 1024;
#[repr(align(8))]
struct Stack(UnsafeCell<[usize; WORDS]>);
// SAFETY: one core; each stack belongs to one task.
unsafe impl Sync for Stack {}
static STACKS: [Stack; 2] = [const { Stack(UnsafeCell::new([0; WORDS])) }; 2];
static SLOTS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
/// What the next PendSV switches to.
static NEXT: AtomicUsize = AtomicUsize::new(0);
static TALLY: AtomicU32 = AtomicU32::new(H0);
static PORT: CortexMPort = CortexMPort::new();

fn top(i: usize) -> *mut usize {
    STACKS[i].0.get().cast::<usize>().wrapping_add(WORDS)
}
extern "C" fn pick() {
    CURRENT_SP_SLOT.store(SLOTS[NEXT.load(Relaxed)].as_ptr() as usize, Relaxed);
}
fn note(v: u32) {
    TALLY.store(fold(TALLY.load(Relaxed), v), Relaxed);
}
extern "C" fn other(arg: usize) -> ! {
    loop {
        note(arg as u32);
        NEXT.store(0, Relaxed);
        pend_switch();
    }
}
fn primask() -> u32 {
    u32::from(cortex_m::register::primask::read().is_inactive())
}
fn mask(on: bool) {
    if on {
        cortex_m::interrupt::disable();
    } else {
        // SAFETY: nothing here relies on the mask.
        unsafe { cortex_m::interrupt::enable() }
    }
}

#[exception]
fn SysTick() {
    tick(&PORT, false);
}

extern "C" fn bench(_: usize) -> ! {
    let port = CortexMPort::new();
    let mut words = [0x1111u32, 0x2222, 0x3333, 0x4444];
    for (name, masked) in [("crit_on", false), ("crit_off", true)] {
        mask(masked);
        row(name, || {
            let p = black_box(&port);
            let w = black_box(&mut words);
            let mut h = H0;
            for i in 0..N {
                p.enter_critical();
                w[0] = w[0].wrapping_add(i);
                p.exit_critical();
                h = fold(h, w[0]);
            }
            fold(h, primask())
        });
    }
    mask(false);
    row("crit_nested", || {
        let p = black_box(&port);
        let mut h = H0;
        for i in 0..N {
            for _ in 0..4 {
                p.enter_critical();
            }
            h = fold(h, i ^ primask());
            for _ in 0..4 {
                p.exit_critical();
            }
            h = fold(h, primask());
        }
        h
    });
    for (name, masked) in [("mask_on", false), ("mask_off", true)] {
        mask(masked);
        row(name, || {
            let p = black_box(&port);
            let w = black_box(&mut words);
            let mut h = H0;
            for i in 0..N {
                let m = p.enter_critical_from_isr();
                w[1] = w[1].wrapping_add(i);
                p.exit_critical_from_isr(m);
                h = fold(h, w[1] ^ m);
            }
            fold(h, primask())
        });
    }
    mask(false);
    row("tick_count", || {
        let p = black_box(&port);
        let mut h = H0;
        for i in 0..N {
            tick(p, false);
            p.count_yield();
            h = fold(h, i);
        }
        fold(fold(h, p.tick_count() as u32), p.yield_count() as u32)
    });
    row("isr_query", || {
        let p = black_box(&port);
        let mut h = H0;
        for i in 0..N {
            p.yield_from_isr(black_box(Woken::NO));
            h = fold(h, i ^ u32::from(p.in_isr()));
        }
        h
    });
    row("sleep_decline", || {
        let mut h = H0;
        for i in 0..N {
            h = fold(h, i ^ suppress_ticks_and_sleep(black_box(5)) as u32);
        }
        h
    });

    row("switch", || {
        for i in 0..N {
            NEXT.store(1, Relaxed);
            pend_switch();
            note(i);
        }
        TALLY.load(Relaxed)
    });
    row("switch_self", || {
        for i in 0..N {
            pend_switch();
            note(i);
        }
        TALLY.load(Relaxed)
    });
    row("switch_fresh", || {
        for i in 0..N {
            // SAFETY: task 1 is parked for good; its stack is ours to reuse.
            let sp = unsafe { init_stack(top(1), other, i as usize) };
            SLOTS[1].store(sp, Relaxed);
            NEXT.store(1, Relaxed);
            pend_switch();
        }
        TALLY.load(Relaxed)
    });
    row("init_stack", || {
        let mut h = H0;
        for i in 0..N {
            let t = black_box(top(1));
            // SAFETY: as above.
            let sp = unsafe { init_stack(t, other, i as usize) };
            // SAFETY: the frame just written.
            let r0 = unsafe { t.wrapping_sub(8).read_volatile() };
            h = fold(h, (t as usize - sp > 60) as u32 ^ r0 as u32);
        }
        h
    });
    hprintln!("RESULT: PASS");
    debug::exit(debug::EXIT_SUCCESS);
    loop {}
}

#[entry]
fn main() -> ! {
    // SAFETY: the timer is ours; full-range reload, enabled.
    unsafe {
        T0.add(2).write_volatile(u32::MAX);
        T0.add(1).write_volatile(u32::MAX);
        T0.write_volatile(1);
    }
    // SAFETY: each stack is `WORDS` words that only its task uses.
    unsafe {
        SLOTS[0].store(init_stack(top(0), bench, 0), Relaxed);
        SLOTS[1].store(init_stack(top(1), other, 0x5a), Relaxed);
    }
    CURRENT_SP_SLOT.store(SLOTS[0].as_ptr() as usize, Relaxed);
    set_scheduler(pick);
    // SAFETY: the stacks are built and the scheduler is installed.
    unsafe { start_first_task() }
}
