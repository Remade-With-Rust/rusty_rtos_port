//! The RISC-V port and the simulator port, as exact rv32 instruction rows.
//!
//! Two shapes for each vein: the common call (one outermost section with
//! interrupts on, a switch between two tasks) and a differently shaped one
//! (already masked, nested, a self-switch, a discarded task).
//!
//! `-O2`, one codegen unit, no LTO: the boundary a downstream crate gets.
#![no_std]
#![no_main]
use panic_halt as _;
mod rig;
use core::cell::UnsafeCell;
use core::hint::black_box;
use rig::{fold, pass, row};
use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;
use rusty_rtos_port_core::SimPort;
use rusty_rtos_port_riscv::{
    clear_switch_request, new_task_context, new_task_context_preemptive, raise_switch,
    switch_context, switch_context_trap, Context, RiscvPort,
};

const H0: u64 = 0xcbf2_9ce4_8422_2325;
const N: u32 = if cfg!(feature = "tiny") { 20 } else { 2_000 };

/// Single-hart state a trap handler shares with the row that armed it.
struct Shared<T>(UnsafeCell<T>);
// SAFETY: one hart; the handler runs only while the row waits for it.
unsafe impl<T> Sync for Shared<T> {}

#[repr(C, align(16))]
struct Stack([u8; 4096]);
static STACK_A: Shared<Stack> = Shared(UnsafeCell::new(Stack([0; 4096])));
static STACK_B: Shared<Stack> = Shared(UnsafeCell::new(Stack([0; 4096])));
/// Task A, task B, `main`.
static CTX: Shared<[Context; 3]> = Shared(UnsafeCell::new([const { Context::new() }; 3]));
/// (running, next) as the software-interrupt handler reads them, and the tally
/// the tasks keep.
static RUN: Shared<[usize; 2]> = Shared(UnsafeCell::new([2, 2]));
static TALLY: Shared<u64> = Shared(UnsafeCell::new(0));

fn ctx(i: usize) -> *mut Context {
    // SAFETY: every caller passes 0, 1 or 2.
    unsafe { CTX.0.get().cast::<Context>().add(i) }
}
fn top(s: &'static Shared<Stack>) -> *mut u8 {
    // SAFETY: one past the end of the static.
    unsafe { s.0.get().cast::<u8>().add(4096) }
}
fn note(v: u64) {
    // SAFETY: one hart, no handler touches the tally.
    unsafe { *TALLY.0.get() = fold(*TALLY.0.get(), v) }
}
fn mie(on: bool) {
    // SAFETY: M-mode; the handlers this can admit are below.
    unsafe {
        if on {
            riscv::register::mstatus::set_mie()
        } else {
            riscv::register::mstatus::clear_mie()
        }
    }
}
fn mie_bit() -> u64 {
    u64::from(riscv::register::mstatus::read().mie())
}

// ---- the cooperative switch -------------------------------------------------

/// Bounce to `main` for ever, saving itself each time.
extern "C" fn coop_body(tag: usize, me: usize) -> ! {
    loop {
        note((tag ^ me) as u64);
        // SAFETY: `main` is suspended in `ctx(2)`.
        unsafe { switch_context(Some(ctx(me)), ctx(2)) }
    }
}
/// Run once and never come back: the outgoing context is discarded.
extern "C" fn coop_once(tag: usize, _me: usize) -> ! {
    note(tag as u64);
    // SAFETY: as above; `None` says nothing will resume this task.
    unsafe { switch_context(None, ctx(2)) };
    loop {}
}

// ---- the preemptive switch --------------------------------------------------

#[export_name = "MachineSoft"]
extern "C" fn machine_soft() {
    clear_switch_request();
    // SAFETY: one hart, inside the trap; the contexts were built below.
    unsafe {
        let run = &mut *RUN.0.get();
        let (from, to) = (run[0], run[1]);
        run[0] = to;
        run[1] = from;
        switch_context_trap(ctx(from), ctx(to));
    }
}
extern "C" fn trap_body(tag: usize, me: usize) -> ! {
    loop {
        note((tag ^ me) as u64);
        raise_switch();
        // The interrupt is taken before the next iteration can note again.
        riscv::asm::nop();
    }
}

#[riscv_rt::entry]
fn main() -> ! {
    let port = RiscvPort::new();
    let mut words = [0x1111u32, 0x2222, 0x3333, 0x4444];

    // Vein: the critical section, interrupts on (a task) and off (a trap, or a
    // caller's own masked region).
    for (name, on) in [("crit_on", true), ("crit_off", false)] {
        mie(on);
        row(name, || {
            let p = black_box(&port);
            let w = black_box(&mut words);
            let mut h = H0;
            for i in 0..N {
                p.enter_critical();
                w[0] = w[0].wrapping_add(i);
                p.exit_critical();
                h = fold(h, u64::from(w[0]));
            }
            fold(fold(h, p.exits()), mie_bit())
        });
    }
    mie(true);
    row("crit_nested", || {
        let p = black_box(&port);
        let mut h = H0;
        for i in 0..N {
            for _ in 0..4 {
                p.enter_critical();
            }
            h = fold(h, u64::from(i) ^ mie_bit());
            for _ in 0..4 {
                p.exit_critical();
            }
            h = fold(h, mie_bit());
        }
        fold(h, p.exits())
    });
    // Two sections over the same fields: what LLVM may keep in a register
    // across the pair, and must not across the mask.
    row("crit_fields", || {
        let p = black_box(&port);
        let w = black_box(&mut words);
        for i in 0..N {
            p.enter_critical();
            w[1] = w[1].wrapping_add(w[0] ^ i);
            w[2] = w[2].rotate_left(3);
            p.exit_critical();
            p.enter_critical();
            w[3] ^= w[1].wrapping_add(w[2]);
            p.exit_critical();
        }
        w.iter().fold(H0, |h, v| fold(h, u64::from(*v)))
    });
    for (name, on) in [("mask_on", true), ("mask_off", false)] {
        mie(on);
        row(name, || {
            let p = black_box(&port);
            let w = black_box(&mut words);
            let mut h = H0;
            for i in 0..N {
                let m = p.set_interrupt_mask_from_isr();
                w[0] = w[0].wrapping_add(i);
                p.clear_interrupt_mask_from_isr(m);
                h = fold(h, u64::from(m) ^ mie_bit());
            }
            fold(h, u64::from(w[0]))
        });
    }
    mie(true);

    // Vein: tick and yield accounting.
    row("tick_count", || {
        let p = black_box(&port);
        let mut h = H0;
        for _ in 0..N {
            p.count_tick();
            p.count_yield();
            h = fold(h, p.tick_count() ^ p.yield_count());
        }
        h
    });
    row("isr_query", || {
        let p = black_box(&port);
        let mut h = H0;
        for _ in 0..N {
            p.yield_from_isr(black_box(Woken::NO));
            let a = p.in_isr();
            p.enter_critical();
            let b = p.in_isr();
            p.exit_critical();
            h = fold(h, u64::from(a) | u64::from(b) << 1);
        }
        h
    });

    // Vein: the context switch.
    mie(false);
    // SAFETY: the stacks are statics nothing else uses; the indices are ours.
    unsafe {
        ctx(0).write(new_task_context(coop_body, 0x77, 0, top(&STACK_A)));
        ctx(1).write(new_task_context(coop_body, 0x99, 1, top(&STACK_B)));
    }
    row("switch_coop", || {
        for i in 0..N {
            // SAFETY: both tasks are resumable and bounce back here.
            unsafe { switch_context(Some(ctx(2)), ctx(black_box(i & 1) as usize)) }
        }
        // SAFETY: the tasks are parked.
        unsafe { *TALLY.0.get() }
    });
    row("switch_discard", || {
        for i in 0..N {
            // SAFETY: a fresh task on a stack the last one has left for good.
            unsafe {
                ctx(0).write(new_task_context(coop_once, i as usize, 0, top(&STACK_A)));
                switch_context(Some(ctx(2)), ctx(0));
            }
        }
        // SAFETY: as above.
        unsafe { *TALLY.0.get() }
    });
    // SAFETY: as above; the software interrupt is the only one enabled.
    unsafe {
        ctx(0).write(new_task_context_preemptive(trap_body, 0x55, 0, top(&STACK_A)));
        riscv::register::mie::set_msoft();
    }
    for (name, to) in [("switch_trap", 0), ("switch_trap_self", 2)] {
        // SAFETY: no switch is in flight.
        unsafe { *RUN.0.get() = [2, to] };
        mie(true);
        row(name, || {
            for _ in 0..N {
                raise_switch();
                riscv::asm::nop();
            }
            // SAFETY: the task is parked.
            unsafe { fold(*TALLY.0.get(), (*RUN.0.get())[1] as u64 ^ mie_bit()) }
        });
        mie(false);
    }

    // Vein: building a task's first context.
    row("new_ctx", || {
        let mut h = H0;
        for i in 0..N {
            // SAFETY: never entered; the builder writes no stack memory.
            let c = black_box(unsafe {
                new_task_context(coop_once, i as usize, 3, black_box(top(&STACK_B)))
            });
            // Relative to the stack: an address would move with the code size.
            let sp = c.sp.wrapping_sub(top(&STACK_B) as usize);
            h = fold(h, (sp ^ c.s[1] ^ c.s[2] ^ c.s[11] ^ c.mepc) as u64);
        }
        h
    });
    row("new_ctx_trap", || {
        let mut h = H0;
        for i in 0..N {
            // SAFETY: as above.
            let c = black_box(unsafe {
                new_task_context_preemptive(coop_once, i as usize, 3, black_box(top(&STACK_B)))
            });
            let sp = c.sp.wrapping_sub(top(&STACK_B) as usize);
            h = fold(h, (sp ^ c.s[1] ^ c.s[2] ^ c.s[11] ^ c.mstatus) as u64);
        }
        h
    });

    // Vein: the simulator port, the conformance corpus's clock.
    let sim = SimPort::new();
    sim.scheduler_started();
    row("sim_crit", || {
        let mut h = H0;
        for _ in 0..N {
            // Opaque every round: `Cell` updates fold into a closed form.
            let p = black_box(&sim);
            p.enter_critical();
            p.exit_critical();
            h = fold(h, u64::from(p.take_tick()));
        }
        fold(h, sim.exits())
    });
    row("sim_nested", || {
        let mut h = H0;
        for _ in 0..N {
            // Opaque every round: `Cell` updates fold into a closed form.
            let p = black_box(&sim);
            for _ in 0..4 {
                p.enter_critical();
            }
            h = fold(h, u64::from(p.nesting()));
            for _ in 0..4 {
                p.exit_critical();
            }
        }
        fold(h, sim.exits())
    });
    row("sim_isr", || {
        let mut h = H0;
        for i in 0..N {
            // Opaque every round: `Cell` updates fold into a closed form.
            let p = black_box(&sim);
            p.set_in_tick_entry(true);
            let m = p.set_interrupt_mask_from_isr();
            h = fold(h, u64::from(p.in_isr()));
            p.clear_interrupt_mask_from_isr(m);
            p.set_in_tick_entry(false);
            p.yield_from_isr(if black_box(i) & 1 == 0 { Woken::YES } else { Woken::NO });
            h = fold(h, u64::from(p.take_yield()));
        }
        fold(h, sim.exits())
    });
    row("sim_unwind", || {
        let mut h = H0;
        for _ in 0..N {
            // Opaque every round: `Cell` updates fold into a closed form.
            let p = black_box(&sim);
            p.count_yield();
            p.enter_critical();
            p.begin_unwind();
            p.exit_critical();
            p.enter_critical();
            p.exit_critical();
            h = fold(h, u64::from(p.end_unwind()));
        }
        fold(fold(h, sim.yields()), sim.exits())
    });
    row("sim_tick", || {
        let mut h = H0;
        for _ in 0..N {
            // Opaque every round: `Cell` updates fold into a closed form.
            let p = black_box(&sim);
            p.raise_tick();
            if p.take_pending_tick() {
                p.count_tick();
            }
            h = fold(h, u64::from(p.take_pending_tick()));
        }
        fold(h, sim.ticks())
    });
    pass()
}
