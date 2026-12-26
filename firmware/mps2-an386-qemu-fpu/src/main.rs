//! The PendSV switch on a core with an FPU, Cortex-M4F.
//!
//! Three tasks, preempted by SysTick. Two keep all thirty-two single-precision
//! registers live across a switch; the third never touches one. So every pair
//! of frame shapes is switched between: extended to basic, basic to extended,
//! and extended to extended.
//!
//! A switch that ignores the FPU breaks in both of the ways this looks for.
//! `s16`-`s31` are callee-saved and nobody stacks them, so one task reads the
//! other's. And a task that has used a float leaves the exception through a
//! 26-word frame where the others leave through an 8-word one; returning by the
//! outgoing task's `EXC_RETURN` pops the wrong size.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

use cortex_m_rt::{entry, exception};
use cortex_m_semihosting::{debug, hprintln};
use panic_semihosting as _;
use rusty_rtos_port_cortex_m::{
    init_stack, set_exception_priorities, set_scheduler, start_first_task, start_tick, tick,
    CortexMPort, CURRENT_SP_SLOT,
};

const STACK_WORDS: usize = 1024;
const TASKS: usize = 3;
/// The task that uses no float.
const INTEGER: usize = 1;
const SWITCHES_WANTED: u32 = 300;

static mut STACKS: [[usize; STACK_WORDS]; TASKS] = [[0; STACK_WORDS]; TASKS];
static SLOTS: [AtomicUsize; TASKS] = [const { AtomicUsize::new(0) }; TASKS];
static NOW: AtomicUsize = AtomicUsize::new(0);
static SWITCHES: AtomicU32 = AtomicU32::new(0);
static LAPS: [AtomicU32; TASKS] = [const { AtomicU32::new(0) }; TASKS];
static PORT: CortexMPort = CortexMPort::new();

/// 0 1 2 1 0 2 ...: every ordered pair of tasks comes round.
const ORDER: [usize; 6] = [0, 1, 2, 1, 0, 2];

extern "C" fn pick_next() {
    let n = SWITCHES.fetch_add(1, Relaxed).wrapping_add(1);
    let next = ORDER[n as usize % ORDER.len()];
    NOW.store(next, Relaxed);
    CURRENT_SP_SLOT.store(SLOTS[next].as_ptr() as usize, Relaxed);
}

/// Load `s0`-`s31`, wait for the switch count to move, and store them back.
#[inline(never)]
fn hold_floats(want: &[u32; 32], got: &mut [u32; 32]) {
    let seen = SWITCHES.load(Relaxed);
    // SAFETY: reads 32 words, writes 32 words, and declares every register it
    // uses. The loop only re-reads an atomic.
    unsafe {
        core::arch::asm!(
            "vldmia {want}, {{s0-s31}}",
            "1:",
            "ldr   {t}, [{count}]",
            "cmp   {t}, {seen}",
            "beq   1b",
            "vstmia {got}, {{s0-s31}}",
            want = in(reg) want.as_ptr(),
            got = in(reg) got.as_mut_ptr(),
            count = in(reg) SWITCHES.as_ptr(),
            seen = in(reg) seen,
            t = out(reg) _,
            out("d0") _, out("d1") _, out("d2") _, out("d3") _,
            out("d4") _, out("d5") _, out("d6") _, out("d7") _,
            out("d8") _, out("d9") _, out("d10") _, out("d11") _,
            out("d12") _, out("d13") _, out("d14") _, out("d15") _,
        );
    }
}

fn sp() -> usize {
    let sp: usize;
    // SAFETY: reads a register.
    unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack)) };
    sp
}

extern "C" fn task(id: usize) -> ! {
    let mut want = [0u32; 32];
    for (i, w) in want.iter_mut().enumerate() {
        *w = 0x4000_0000 | (id as u32) << 16 | i as u32;
    }
    let mut got = want;
    let home = sp();
    let mut seen = 0;
    loop {
        if id == INTEGER {
            while SWITCHES.load(Relaxed) == seen {
                core::hint::spin_loop();
            }
            seen = SWITCHES.load(Relaxed);
        } else {
            hold_floats(&want, &mut got);
        }
        if let Some(i) = (0..32).find(|&i| got[i] != want[i]) {
            hprintln!("task {}: s{} is {:#x}, not {:#x}", id, i, got[i], want[i]);
            finish(false);
        }
        if sp() != home {
            hprintln!("task {}: sp moved from {:#x} to {:#x}", id, home, sp());
            finish(false);
        }
        LAPS[id].fetch_add(1, Relaxed);
        if SWITCHES.load(Relaxed) >= SWITCHES_WANTED {
            finish(true);
        }
    }
}

fn finish(intact: bool) -> ! {
    cortex_m::interrupt::disable();
    let laps = [0, 1, 2].map(|i| LAPS[i].load(Relaxed));
    hprintln!("switches={} laps={:?} ticks={}", SWITCHES.load(Relaxed), laps, PORT.tick_count());
    if intact && laps.iter().all(|&l| l > 20) {
        hprintln!("RESULT: PASS -- s0-s31 and every stack survived every switch");
        debug::exit(debug::EXIT_SUCCESS);
    } else {
        hprintln!("RESULT: FAIL -- the switch lost floating-point state");
        debug::exit(debug::EXIT_FAILURE);
    }
    loop {
        core::hint::spin_loop();
    }
}

#[exception]
fn SysTick() {
    tick(&PORT, true);
}

/// A frame popped at the wrong size usually ends here.
#[exception]
unsafe fn HardFault(_frame: &cortex_m_rt::ExceptionFrame) -> ! {
    hprintln!("HardFault while task {} was current", NOW.load(Relaxed));
    finish(false)
}

#[entry]
fn main() -> ! {
    hprintln!("=== the Kairos PendSV switch with an FPU (mps2-an386, Cortex-M4F) ===");
    set_exception_priorities();
    for (i, slot) in SLOTS.iter().enumerate() {
        let top = (&raw mut STACKS)
            .cast::<usize>()
            .wrapping_add((i + 1) * STACK_WORDS);
        // SAFETY: `top` is one past this task's own `STACK_WORDS` words.
        slot.store(unsafe { init_stack(top, task, i) }, Relaxed);
    }
    set_scheduler(pick_next);
    CURRENT_SP_SLOT.store(SLOTS[0].as_ptr() as usize, Relaxed);
    start_tick(20_000);
    // SAFETY: the stacks are built, the scheduler is installed, and
    // `CURRENT_SP_SLOT` names task 0's slot.
    unsafe { start_first_task() }
}
