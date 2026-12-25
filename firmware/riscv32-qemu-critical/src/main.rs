//! What the kernel takes the RISC-V masks to mean, checked against a handler.
//!
//! A critical section must bound the memory accesses inside it.
//!
//! The machine timer writes a plain word; `main` polls that word, each read
//! inside its own critical section. That is the shape every kernel field has:
//! ordinary memory, shared with a handler, guarded by the mask alone.
//!
//! A pair whose `asm!` promises to touch no memory (`nomem`, no fence) lets the
//! compiler hoist the read out of the loop, because nothing in the loop could
//! change it. The poll then spins on a register. So the failure is a stale
//! value, reported after [`LAPS`] laps, and it needs an optimised build.

#![no_std]
#![no_main]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use panic_halt as _;
use riscv_rt::entry;
use riscv_semihosting::{debug, hprintln};
use rusty_rtos_core::port::Port;
use rusty_rtos_port_riscv::RiscvPort;

const CLINT_MTIMECMP: usize = 0x0200_4000;
const CLINT_MTIME: usize = 0x0200_BFF8;
/// Laps before the cell gives up. The timer fires within a few thousand.
const LAPS: u32 = 1_000_000;

static PORT: RiscvPort = RiscvPort::new();

/// Ordinary shared memory: written by the handler, read under the mask.
struct Word(UnsafeCell<u32>);
// SAFETY: one hart; every task-side access is inside a critical section and
// the handler cannot run during one.
#[expect(unsafe_code, reason = "a word shared with a handler, as a kernel's are")]
unsafe impl Sync for Word {}
static WORD: Word = Word(UnsafeCell::new(0));
/// The same event through an atomic, which the compiler must re-read: it says
/// the handler ran, whatever the plain word seemed to say.
static FIRED: AtomicU32 = AtomicU32::new(0);
/// Handlers entered in which the port did not say it was in one.
static NOT_ISR: AtomicU32 = AtomicU32::new(0);

fn set_timer(at: u64) {
    // SAFETY: the CLINT is mapped at a fixed address on QEMU `virt`.
    #[expect(unsafe_code, reason = "the machine's own timer register")]
    unsafe {
        (CLINT_MTIMECMP as *mut u64).write_volatile(at);
    }
}

#[unsafe(export_name = "MachineTimer")]
extern "C" fn machine_timer() {
    set_timer(u64::MAX);
    NOT_ISR.fetch_add(u32::from(!PORT.in_isr()), Ordering::Relaxed);
    // SAFETY: the handler runs only outside `main`'s critical sections.
    #[expect(unsafe_code, reason = "the handler's half of the shared word")]
    unsafe {
        *WORD.0.get() = 1;
    }
    FIRED.store(1, Ordering::Relaxed);
}

/// Poll the word, each read inside one section of the pair under test, until
/// the timer has written it. Answers (what the poll saw, laps it took).
#[inline(always)]
fn poll(enter: impl Fn() -> u32, exit: impl Fn(u32)) -> (u32, u32) {
    // SAFETY: interrupts reach this word only through the handler above, whose
    // timer is not armed yet.
    #[expect(unsafe_code, reason = "resetting the word between the two pairs")]
    unsafe {
        *WORD.0.get() = 0;
    }
    FIRED.store(0, Ordering::Relaxed);
    // SAFETY: reads the CLINT clock.
    #[expect(unsafe_code, reason = "the machine's own clock")]
    let now = unsafe { (CLINT_MTIME as *const u64).read_volatile() };
    set_timer(now + 200);
    let mut laps = 0;
    loop {
        let mask = enter();
        // SAFETY: inside a critical section, so the handler is held off.
        #[expect(unsafe_code, reason = "the task's half of the shared word")]
        let word = unsafe { *WORD.0.get() };
        exit(mask);
        laps += 1;
        if word != 0 || laps >= LAPS {
            return (word, laps);
        }
    }
}

#[entry]
fn main() -> ! {
    hprintln!("=== the RISC-V masks bound the memory accesses inside them (QEMU virt) ===");
    set_timer(u64::MAX);
    // SAFETY: enables the one interrupt handled here.
    #[expect(unsafe_code, reason = "arming the machine's own timer")]
    unsafe {
        riscv::register::mie::set_mtimer();
        riscv::register::mstatus::set_mie();
    }

    let mut failed = false;
    let mut check = |name: &str, (seen, laps): (u32, u32)| {
        let fired = FIRED.load(Ordering::Relaxed);
        let ok = fired == 1 && seen == 1;
        failed |= !ok;
        let verdict = if ok { "ok  " } else { "FAIL" };
        hprintln!("{} {} fired={} seen={} laps={}", verdict, name, fired, seen, laps);
    };
    check(
        "enter_critical / exit_critical        ",
        poll(
            || {
                PORT.enter_critical();
                0
            },
            |_| PORT.exit_critical(),
        ),
    );
    check(
        "set / clear_interrupt_mask_from_isr   ",
        poll(
            || PORT.set_interrupt_mask_from_isr(),
            |mask| PORT.clear_interrupt_mask_from_isr(mask),
        ),
    );

    // `in_isr` picks which half of an API a caller takes, so a handler must
    // read `true`; so may a task inside a section, and a task outside one
    // must not.
    let outside = PORT.in_isr();
    PORT.enter_critical();
    let inside = PORT.in_isr();
    PORT.exit_critical();
    let missed = NOT_ISR.load(Ordering::Relaxed);
    let ok = missed == 0 && inside && !outside;
    failed |= !ok;
    let verdict = if ok { "ok  " } else { "FAIL" };
    hprintln!("{} in_isr: handler missed={} section={} task={}", verdict, missed, inside, outside);

    if failed {
        hprintln!("RESULT: FAIL -- a mask does not mean what the kernel takes it to");
        debug::exit(debug::EXIT_FAILURE);
    } else {
        hprintln!("RESULT: PASS -- sections bound their reads, and a handler knows it is one");
        debug::exit(debug::EXIT_SUCCESS);
    }
    loop {
        core::hint::spin_loop();
    }
}
