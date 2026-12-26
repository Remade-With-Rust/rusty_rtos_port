#![no_std]
//! `rusty_rtos_port-riscv` — the Kairos RISC-V port.
//!
//! RV32, for QEMU `virt` and for the ESP32-C6/C61/H2/P4 family.
//!
//! # Simpler than Xtensa, and not for the reason you would guess
//!
//! Xtensa's difficulty is the register windows: a task several calls deep
//! has live frames in a 64-entry file that must reach its own stack before
//! anything else runs. RISC-V has no windows, so there is nothing to spill.
//!
//! But it is NOT simply "Cortex-M with different names", and the difference
//! is worth stating because it decides the design:
//!
//! | | who saves the callee-saved registers |
//! |---|---|
//! | Cortex-M | the hardware stacks `r0-r3, r12, lr, pc, xPSR`; the port adds `r4-r11` |
//! | Xtensa | the window spill, driven by `xtensa-lx-rt`'s exception entry |
//! | **RISC-V** | **nobody — the port must do all of it** |
//!
//! A RISC-V trap saves *nothing* to the stack. `riscv-rt`'s entry saves the
//! caller-saved registers into a `TrapFrame` so a normal Rust handler can
//! run, and the callee-saved ones survive only because that handler is an
//! ordinary function that preserves them. For a context switch they belong
//! to the outgoing task and have to be written down, so this port keeps its
//! own frame: `ra`, `sp` and `s0`–`s11`.
//!
//! # The switch still happens in the trap
//!
//! The lesson from the Xtensa port holds: the decision and the register
//! swap are one step, taken where the context is already captured. A yield
//! raises the machine software interrupt through the CLINT; the handler
//! swaps and returns. [`Port::COMMITS_SWITCH`] is `true` for exactly that
//! reason — the kernel must not move `current` at the point of the yield,
//! because the registers do not move until the trap is taken.
//!
//! # Unsafe
//!
//! Every use is fenced with `#[expect(unsafe_code)]` and a justification.
//! See `UNSAFE.md`.

#[cfg(target_arch = "riscv32")]
use core::sync::atomic::compiler_fence;
use core::sync::atomic::{AtomicU32, Ordering};

use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;

/// Kani proofs of the stack builder (hardening gate H-30).
#[cfg(kani)]
mod proofs;

/// Crate version, for manifests and logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The CLINT's `msip` register for hart 0 on QEMU `virt`.
///
/// Writing 1 raises the machine software interrupt; writing 0 clears it.
/// The ESP32-C6 family reaches the same interrupt through its own
/// peripheral, which is why this is a constant a board can override rather
/// than something baked into the switch.
pub const CLINT_MSIP: usize = 0x0200_0000;

/// How many registers the port itself saves: `ra`, `sp`, `s0`–`s11`.
pub const SAVED_REGISTERS: usize = 14;

/// The saved machine state of one task.
///
/// Only the registers a trap does NOT already preserve. `riscv-rt` captures
/// the caller-saved set into its own `TrapFrame` on the way in and restores
/// it on the way out, so duplicating it here would be two places that must
/// agree about the same bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Context {
    /// Return address — where the task resumes.
    pub ra: usize,
    /// Stack pointer.
    pub sp: usize,
    /// Callee-saved `s0`–`s11`.
    pub s: [usize; 12],
    /// `mepc` — where the task resumes when the trap exits.
    ///
    /// Only the PREEMPTIVE path uses this. A cooperative switch happens at a
    /// call site and resumes through `ra`; a preemptive one resumes through
    /// `mret`, and `mret` jumps to `mepc`.
    ///
    /// Saving it is **not optional, and that is measured rather than
    /// asserted**: the `mepc` in the CSR at the moment of a switch belongs to
    /// the task being switched OUT, so a port that leaves it alone resumes
    /// each task at the other one's address. Deleting the restore hangs
    /// `riscv32-qemu-preempt` on the spot.
    pub mepc: usize,
    /// `mstatus` — in particular `MPIE`, which `mret` copies into `MIE`.
    ///
    /// Saved and restored because a task's interrupt state is its own: a task
    /// preempted inside a critical section must come back with that section
    /// still in force.
    ///
    /// **It is NOT what makes preemption work, and an earlier version of this
    /// comment said it was.** Removing the restore and re-running
    /// `riscv32-qemu-preempt` still passes, because the trap entry has already
    /// copied the live `MIE` into `MPIE`, so `mret` re-enables interrupts
    /// without our help. The two lines that ARE load bearing are [`mepc`]
    /// below and the `mret` in `kairos_riscv_trampoline_trap`; removing
    /// either hangs the cell. Poison-proved, all three.
    ///
    /// [`mepc`]: Context::mepc
    pub mstatus: usize,
}

impl Context {
    /// An empty context, for a slot the first switch will fill in.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ra: 0,
            sp: 0,
            s: [0; 12],
            mepc: 0,
            mstatus: 0,
        }
    }
}

/// Zero, without saying so to the compiler.
///
/// The nine zero words of a fresh context are one more than LLVM will write as
/// stores on this target, so it called `memset` for them: about 45 instructions,
/// most of them deciding how to start. A value it cannot see is nine stores.
#[inline(always)]
fn opaque_zero() -> usize {
    core::hint::black_box(0)
}

/// Build the saved context of a task that has never run.
///
/// `stack_top` is one past the highest usable byte; it is rounded down to
/// the 16-byte alignment the ABI requires of `sp`. When the task is first
/// switched to, `wrapper` runs with `task_fn` and `param` as its arguments.
///
/// The wrapper exists because a task body must not simply `return`: there is
/// nothing beneath it to return into.
///
/// # Safety
///
/// `stack_top` must be one past a writable stack that outlives the task.
#[expect(unsafe_code, reason = "writing the initial frame")]
#[must_use]
pub unsafe fn new_task_context(
    wrapper: extern "C" fn(task_fn: usize, param: usize) -> !,
    task_fn: usize,
    param: usize,
    stack_top: *mut u8,
) -> Context {
    // Pointer-width arithmetic, narrowed nowhere: the Xtensa port shipped a
    // version that did this in `u32` and wrote through a truncated address
    // the first time a host test called it.
    let top = (stack_top as usize) & !0xf;
    // A fresh task resumes through a TRAMPOLINE, not straight into the
    // wrapper, and the reason is the calling convention.
    //
    // The switch restores only the callee-saved set — `ra`, `sp`, `s0`-`s11`
    // — because those are the registers a trap does not preserve. A
    // `extern "C"` function reads its arguments from `a0`/`a1`, which are
    // caller-saved and therefore NOT in that set. Putting the arguments in
    // `s0`/`s1` and jumping straight to the wrapper hands it whatever
    // `a0`/`a1` happened to hold: the first version of this port did that
    // and hung on the first switch.
    //
    // So the entry point and its two arguments travel in `s0`-`s2`, and
    // three `mv` instructions put them where the ABI expects.
    let entry = wrapper as *const () as usize;
    let z = opaque_zero();
    Context {
        ra: (kairos_riscv_trampoline as *const ()) as usize,
        sp: top,
        s: [entry, task_fn, param, z, z, z, z, z, z, z, z, z],
        mepc: z,
        mstatus: z,
    }
}

#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "the trampoline is defined in this crate's asm")]
unsafe extern "C" {
    /// Defined in this crate's assembly; see [`new_task_context`].
    fn kairos_riscv_trampoline();
    /// Defined in this crate's assembly; see [`new_task_context_preemptive`].
    fn kairos_riscv_trampoline_trap();
}

/// Off RISC-V the trampoline is a plain address for the frame arithmetic.
#[cfg(not(target_arch = "riscv32"))]
extern "C" fn kairos_riscv_trampoline() {}

/// Off RISC-V, as above.
#[cfg(not(target_arch = "riscv32"))]
extern "C" fn kairos_riscv_trampoline_trap() {}

/// Swap the running task.
///
/// Called from inside the switching trap. `current` is where the outgoing
/// task's registers are written — `None`, or null, when it is discarded — and
/// `next` is the task to resume.
///
/// # Safety
///
/// `current`, unless it is `None` or null, must be valid for writing a
/// [`Context`]. `next` must be valid, and must hold a context built by
/// [`new_task_context`] or written by a previous call to this.
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "the context switch itself")]
#[inline(always)]
pub unsafe fn switch_context(current: Option<*mut Context>, next: *const Context) {
    // Two entries, and the choice made here rather than in the asm: a caller
    // nearly always knows what it has, and then nothing is tested anywhere. A
    // pointer the compiler cannot see through costs it one branch.
    //
    // SAFETY: the contract above. `kairos_riscv_switch` writes the outgoing
    // registers through `a0` and loads the incoming ones from `a1`;
    // `kairos_riscv_resume` is its second half and reads `a1` alone. Neither
    // touches memory outside those two structs.
    unsafe {
        match current {
            Some(current) if !current.is_null() => core::arch::asm!(
                "call kairos_riscv_switch",
                in("a0") current,
                in("a1") next,
                clobber_abi("C"),
            ),
            _ => core::arch::asm!(
                "call kairos_riscv_resume",
                in("a1") next,
                clobber_abi("C"),
            ),
        }
    }
}

/// Off RISC-V this does nothing, so callers keep type-checking on the host.
///
/// # Safety
/// As the RISC-V version; this one is a no-op.
#[cfg(not(target_arch = "riscv32"))]
#[expect(unsafe_code, reason = "signature parity with the RISC-V version")]
#[inline(always)]
pub unsafe fn switch_context(_current: Option<*mut Context>, _next: *const Context) {}

/// Swap the running task from inside a trap, so the incoming task resumes
/// through `mret`.
///
/// # Why this is a second function and not a flag on the first
///
/// [`switch_context`] resumes a task by RETURNING to its `ra`. That is
/// exactly right at a call site, and it is what makes a cooperative yield 29
/// instructions against FreeRTOS's 83.
///
/// It is wrong inside a trap. A trap is left with `mret`, which restores
/// `MIE` from `MPIE` and jumps to `mepc`; a task entered with `ret` instead
/// keeps running in trap context with interrupts masked, and the hart takes
/// no further interrupts — the first preemptive switch becomes the last.
/// That was a real defect, witnessed by
/// `rusty_rtos_port/firmware/riscv32-qemu-preempt`.
///
/// So this one also swaps `mepc` and `mstatus`, and a fresh task leaves its
/// first trap through `mret` rather than `ret`. Keeping the two switches
/// apart means a yield still pays only for what a yield needs.
///
/// Of those three changes, poison-proving says **`mepc` and the `mret` are
/// what make it work** — remove either and the cell hangs — while `mstatus`
/// is correctness for the general case rather than the thing that was
/// broken. See [`Context::mstatus`].
///
/// # Safety
///
/// Must be called from inside a trap handler. Both pointers must be valid,
/// and `next` must hold a context built by [`new_task_context_preemptive`]
/// or written by a previous call to this.
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "the context switch itself")]
#[inline(always)]
pub unsafe fn switch_context_trap(current: *mut Context, next: *const Context) {
    // SAFETY: the contract above.
    unsafe {
        core::arch::asm!(
            "call kairos_riscv_switch_trap",
            in("a0") current,
            in("a1") next,
            clobber_abi("C"),
        );
    }
}

/// Off RISC-V this does nothing, so callers keep type-checking on the host.
///
/// # Safety
/// As the RISC-V version; this one is a no-op.
#[cfg(not(target_arch = "riscv32"))]
#[expect(unsafe_code, reason = "signature parity with the RISC-V version")]
#[inline(always)]
pub unsafe fn switch_context_trap(_current: *mut Context, _next: *const Context) {}

/// `mstatus` for a task that has never run: `MPIE` set so `mret` enables
/// interrupts, and `MPP` = M-mode so it returns to the privilege it left.
///
/// FreeRTOS computes the same value (`0x188 << 4`) in
/// `pxPortInitialiseStack`, ORing it into the live `mstatus` to preserve the
/// FPU and VPU dirty bits. This port has no FPU save, so there is nothing to
/// preserve and the constant stands alone.
pub const FRESH_MSTATUS: usize = 0x1880;

/// Build the saved context of a task that has never run, for the PREEMPTIVE
/// path.
///
/// The difference from [`new_task_context`] is where the task resumes from.
/// There, the first switch `ret`s into a trampoline and falls straight into
/// the wrapper. Here the first switch happens inside a trap, so the task must
/// leave through `mret` like any preempted task would — otherwise it runs
/// with interrupts masked for ever.
///
/// So `mepc` is the wrapper and `mstatus` carries `MPIE`, and the trampoline
/// this context returns to does nothing but move the two arguments into
/// place and `mret`.
///
/// # Safety
///
/// `stack_top` must be one past a writable stack that outlives the task.
#[expect(unsafe_code, reason = "writing the initial frame")]
#[must_use]
pub unsafe fn new_task_context_preemptive(
    wrapper: extern "C" fn(task_fn: usize, param: usize) -> !,
    task_fn: usize,
    param: usize,
    stack_top: *mut u8,
) -> Context {
    let z = opaque_zero();
    // The arguments travel in `s1`/`s2` for the same reason as the
    // cooperative path: a switch restores only the callee-saved set, and a
    // `extern "C"` function reads its arguments from the caller-saved one.
    Context {
        ra: (kairos_riscv_trampoline_trap as *const ()) as usize,
        sp: (stack_top as usize) & !0xf,
        s: [z, task_fn, param, z, z, z, z, z, z, z, z, z],
        mepc: (wrapper as *const ()) as usize,
        mstatus: FRESH_MSTATUS,
    }
}

/// The switch itself.
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "the context switch itself")]
mod asm {
    core::arch::global_asm!(
        ".section .text.kairos_riscv_switch,\"ax\"",
        ".align 2",
        ".global kairos_riscv_switch",
        ".type kairos_riscv_switch, @function",
        "kairos_riscv_switch:",
        // a0 = *mut Context for the outgoing task.
        // a1 = *const Context for the incoming task.
        //
        // Fourteen words, in the order `Context` declares them: ra, sp,
        // then s0-s11. `#[repr(C)]` is what makes that order a contract
        // rather than a coincidence.
        "  sw    ra, 0(a0)",
        "  sw    sp, 4(a0)",
        "  sw    s0, 8(a0)",
        "  sw    s1, 12(a0)",
        "  sw    s2, 16(a0)",
        "  sw    s3, 20(a0)",
        "  sw    s4, 24(a0)",
        "  sw    s5, 28(a0)",
        "  sw    s6, 32(a0)",
        "  sw    s7, 36(a0)",
        "  sw    s8, 40(a0)",
        "  sw    s9, 44(a0)",
        "  sw    s10, 48(a0)",
        "  sw    s11, 52(a0)",
        // Falls through: a second entry, for an outgoing task that is being
        // discarded and has nowhere to be saved.
        ".global kairos_riscv_resume",
        ".type kairos_riscv_resume, @function",
        "kairos_riscv_resume:",
        "  lw    ra, 0(a1)",
        "  lw    sp, 4(a1)",
        "  lw    s0, 8(a1)",
        "  lw    s1, 12(a1)",
        "  lw    s2, 16(a1)",
        "  lw    s3, 20(a1)",
        "  lw    s4, 24(a1)",
        "  lw    s5, 28(a1)",
        "  lw    s6, 32(a1)",
        "  lw    s7, 36(a1)",
        "  lw    s8, 40(a1)",
        "  lw    s9, 44(a1)",
        "  lw    s10, 48(a1)",
        "  lw    s11, 52(a1)",
        "  ret",
        ".size kairos_riscv_resume, . - kairos_riscv_resume",
        ".size kairos_riscv_switch, . - kairos_riscv_switch",
        // A fresh task lands here rather than in its entry point, because
        // the switch restores callee-saved registers and the C ABI passes
        // arguments in caller-saved ones. See `new_task_context`.
        ".section .text.kairos_riscv_trampoline,\"ax\"",
        ".align 2",
        ".global kairos_riscv_trampoline",
        ".type kairos_riscv_trampoline, @function",
        "kairos_riscv_trampoline:",
        "  mv    a0, s1", // task_fn
        "  mv    a1, s2", // param
        "  jr    s0",     // the wrapper, which never returns
        ".size kairos_riscv_trampoline, . - kairos_riscv_trampoline",
        // ------------------------------------------------------------------
        // The PREEMPTIVE switch. Same fourteen registers, plus the two CSRs
        // that decide how the trap is left: `mepc` (where) and `mstatus`
        // (with what interrupt state). Without those two a task entered from
        // a trap runs with interrupts masked for ever -- which is exactly
        // the defect `riscv32-qemu-preempt` witnessed.
        //
        // Each CSR is swapped for the incoming value in one `csrrw`, where a
        // read and then a write is two instructions. That puts the outgoing
        // value in memory AFTER the incoming one is read, so a task switched to
        // itself has to leave first: it would otherwise resume at whatever its
        // `Context` held from last time. There is nothing to do for it anyway.
        //
        // `t0` is scratch. It is caller-saved, so `riscv-rt`'s trap epilogue
        // reloads it from the INCOMING task's frame on the way out; clobbering
        // it after `sp` has moved is therefore safe.
        ".section .text.kairos_riscv_switch_trap,\"ax\"",
        ".align 2",
        ".global kairos_riscv_switch_trap",
        ".type kairos_riscv_switch_trap, @function",
        "kairos_riscv_switch_trap:",
        "  beq   a0, a1, 1f",
        "  sw    ra, 0(a0)",
        "  sw    sp, 4(a0)",
        "  sw    s0, 8(a0)",
        "  sw    s1, 12(a0)",
        "  sw    s2, 16(a0)",
        "  sw    s3, 20(a0)",
        "  sw    s4, 24(a0)",
        "  sw    s5, 28(a0)",
        "  sw    s6, 32(a0)",
        "  sw    s7, 36(a0)",
        "  sw    s8, 40(a0)",
        "  sw    s9, 44(a0)",
        "  sw    s10, 48(a0)",
        "  sw    s11, 52(a0)",
        "  lw    ra, 0(a1)",
        "  lw    sp, 4(a1)",
        "  lw    s0, 8(a1)",
        "  lw    s1, 12(a1)",
        "  lw    s2, 16(a1)",
        "  lw    s3, 20(a1)",
        "  lw    s4, 24(a1)",
        "  lw    s5, 28(a1)",
        "  lw    s6, 32(a1)",
        "  lw    s7, 36(a1)",
        "  lw    s8, 40(a1)",
        "  lw    s9, 44(a1)",
        "  lw    s10, 48(a1)",
        "  lw    s11, 52(a1)",
        "  lw    t0, 56(a1)",
        "  csrrw t0, mepc, t0",
        "  sw    t0, 56(a0)",
        "  lw    t0, 60(a1)",
        "  csrrw t0, mstatus, t0",
        "  sw    t0, 60(a0)",
        "1:",
        "  ret",
        ".size kairos_riscv_switch_trap, . - kairos_riscv_switch_trap",
        // A task that has never run cannot `ret` into `_start_trap_rust`:
        // there is no frame of that function on its stack to return into.
        // So it leaves the trap here instead, which is also what lets it
        // pick up the interrupt state `mstatus` carries.
        ".section .text.kairos_riscv_trampoline_trap,\"ax\"",
        ".align 2",
        ".global kairos_riscv_trampoline_trap",
        ".type kairos_riscv_trampoline_trap, @function",
        "kairos_riscv_trampoline_trap:",
        "  mv    a0, s1", // task_fn
        "  mv    a1, s2", // param
        "  mret",         // -> mepc, which is the wrapper
        ".size kairos_riscv_trampoline_trap, . - kairos_riscv_trampoline_trap",
    );
}

// -------------------------------------------------------------- counters --

/// Read `mcycle`, the architectural cycle counter.
///
/// This is the register the Cortex-M does not have under QEMU — DWT is
/// unimplemented there, which is why the mission plan says cycle rows come
/// from silicon. RISC-V defines `mcycle` in the ISA, so whether it means
/// anything under an emulator is a question to MEASURE rather than assume,
/// and the switch cell measures it.
#[cfg(target_arch = "riscv32")]
#[must_use]
pub fn mcycle() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: reads two CSRs; touches no memory and cannot fault at
    // machine level.
    #[expect(unsafe_code, reason = "reading a counter CSR")]
    unsafe {
        core::arch::asm!("csrr {0}, mcycle", "csrr {1}, mcycleh", out(reg) lo, out(reg) hi, options(nomem, nostack));
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

/// `minstret`: instructions retired. A *work* count rather than a clock,
/// which is the instrument this family prefers.
#[cfg(target_arch = "riscv32")]
#[must_use]
pub fn minstret() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: as `mcycle`.
    #[expect(unsafe_code, reason = "reading a counter CSR")]
    unsafe {
        core::arch::asm!("csrr {0}, minstret", "csrr {1}, minstreth", out(reg) lo, out(reg) hi, options(nomem, nostack));
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Off RISC-V there is no `mcycle`; the signature is kept so callers
/// type-check on the host.
#[cfg(not(target_arch = "riscv32"))]
#[must_use]
pub fn mcycle() -> u64 {
    0
}

/// As [`mcycle`].
#[cfg(not(target_arch = "riscv32"))]
#[must_use]
pub fn minstret() -> u64 {
    0
}

// ------------------------------------------------------------- the port --

/// The Kairos RISC-V port.
#[derive(Debug, Default)]
pub struct RiscvPort {
    nesting: AtomicU32,
    /// Whether `mstatus.MIE` was set when the outermost section began.
    was_enabled: AtomicU32,
    yields: AtomicU32,
    ticks: AtomicU32,
    exits: AtomicU32,
}

impl RiscvPort {
    /// A port with nothing counted yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nesting: AtomicU32::new(0),
            was_enabled: AtomicU32::new(0),
            yields: AtomicU32::new(0),
            ticks: AtomicU32::new(0),
            exits: AtomicU32::new(0),
        }
    }

    /// Ticks delivered so far.
    #[must_use]
    #[inline]
    pub fn tick_count(&self) -> u64 {
        u64::from(self.ticks.load(Ordering::Relaxed))
    }

    /// Count one tick. A firmware calls this from its timer trap.
    #[inline]
    pub fn note_tick(&self) {
        self.ticks.fetch_add(1, Ordering::Relaxed);
    }

    /// `portYIELD()` calls counted.
    #[must_use]
    #[inline]
    pub fn yield_count(&self) -> u64 {
        u64::from(self.yields.load(Ordering::Relaxed))
    }
}

/// Clear `mstatus.MIE`, answering the OLD value of the bit -- `8` if it had been
/// set, `0` if not.
///
/// The raw bit rather than a `bool`, because both callers only ever test it
/// against zero and the only place it is stored is a `u32`. As a `bool` the
/// round trip cost an extraction: `csrrci` leaves the bit in position 3, so
/// `old & 8 != 0` followed by `u32::from` compiled to `slli 0x1c` + `srli 0x1f`.
/// Masking in place is one `andi 8`.
///
/// None of this, [`unmask_interrupts`] and [`restore_interrupts`] says `nomem`, and that is load
/// bearing. The CSR write touches no memory, but it decides who else may, so
/// the compiler must not carry an access across it. With `nomem` it did: a
/// plain word read inside a section in a loop was read once, before the loop
/// (`firmware/riscv32-qemu-critical`, witnessed on both pairs).
#[cfg(target_arch = "riscv32")]
#[inline(always)]
fn mask_interrupts() -> u32 {
    let old: usize;
    // SAFETY: clears the global interrupt-enable bit and reports its old
    // value in one instruction; cannot fault at machine level.
    #[expect(unsafe_code, reason = "the critical section is an mstatus write")]
    unsafe {
        core::arch::asm!("csrrci {0}, mstatus, 8", out(reg) old, options(nostack));
    }
    (old & 8) as u32
}

/// Set `mstatus.MIE`. A compiler barrier, as [`mask_interrupts`] is and for the
/// same reason.
#[cfg(target_arch = "riscv32")]
#[inline(always)]
fn unmask_interrupts() {
    // SAFETY: sets the global interrupt-enable bit; cannot fault at machine
    // level.
    #[expect(unsafe_code, reason = "the critical section is an mstatus write")]
    unsafe {
        core::arch::asm!("csrsi mstatus, 8", options(nostack));
    }
}

/// Put `mstatus.MIE` back to what [`mask_interrupts`] answered: set it for `8`,
/// leave it for `0`. A compiler barrier, as that is and for the same reason.
///
/// The old bit is the operand of the write, not the condition of one: `csrs`
/// with a zero source sets nothing. That is one instruction for both answers
/// where testing it cost a branch and then the write.
///
/// `was` must be `0` or `8`; any other bit would be set in `mstatus` as well.
#[cfg(target_arch = "riscv32")]
#[inline(always)]
fn restore_interrupts(was: u32) {
    // SAFETY: sets the global interrupt-enable bit or nothing, by the contract
    // above; cannot fault at machine level.
    #[expect(unsafe_code, reason = "the critical section is an mstatus write")]
    unsafe {
        core::arch::asm!("csrs mstatus, {0}", in(reg) was, options(nostack));
    }
}

#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
fn mask_interrupts() -> u32 {
    0
}

#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
fn unmask_interrupts() {}

#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
fn restore_interrupts(_was: u32) {}

/// Whether `mstatus.MIE` is clear: in a trap, or in a masked section.
#[cfg(target_arch = "riscv32")]
#[inline(always)]
fn interrupts_masked(_nesting: &AtomicU32) -> bool {
    let status: usize;
    // SAFETY: reads a CSR; touches no memory and cannot fault at machine
    // level.
    #[expect(unsafe_code, reason = "reading mstatus")]
    unsafe {
        core::arch::asm!("csrr {0}, mstatus", out(reg) status, options(nomem, nostack));
    }
    status & 8 == 0
}

/// Off RISC-V the count is the only mask there is.
#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
fn interrupts_masked(nesting: &AtomicU32) -> bool {
    nesting.load(Ordering::Relaxed) != 0
}

/// Raise the machine software interrupt.
///
/// A compiler barrier on both sides. The switch happens inside this call, so
/// what the task wrote before it must be in memory for whoever runs next, and
/// what it reads after it must be read again. A volatile write orders neither:
/// without the fences a plain write before a request was dropped because
/// another one followed it (`firmware/riscv32-qemu-preempt`).
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "raising an interrupt is a device write")]
#[inline]
pub fn raise_switch() {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: `CLINT_MSIP` is the CLINT's software-interrupt register for
    // hart 0 on this machine; writing 1 raises it and nothing else.
    unsafe {
        (CLINT_MSIP as *mut u32).write_volatile(1);
    }
    compiler_fence(Ordering::SeqCst);
}

/// Clear the machine software interrupt. The handler must do this first.
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "clearing an interrupt is a device write")]
#[inline]
pub fn clear_switch_request() {
    // SAFETY: as `raise_switch`.
    unsafe {
        (CLINT_MSIP as *mut u32).write_volatile(0);
    }
}

/// Off RISC-V there is no CLINT and nothing to raise.
#[cfg(not(target_arch = "riscv32"))]
#[inline]
pub fn raise_switch() {}

/// As [`raise_switch`].
#[cfg(not(target_arch = "riscv32"))]
#[inline]
pub fn clear_switch_request() {}

impl Port for RiscvPort {
    /// This port SWITCHES STACKS, so the kernel must not commit a switch at
    /// the point of the yield — the registers do not move until the trap is
    /// taken. See the Xtensa port for what happens when it does.
    const COMMITS_SWITCH: bool = true;

    #[inline]
    fn yield_now(&self) {
        // No counter here: `Kernel::port_yield` calls `count_yield` just
        // before this, and counting in both places doubles every yield.
        raise_switch();
    }

    #[inline]
    fn yield_from_isr(&self, woken: Woken) {
        if woken == Woken::YES {
            raise_switch();
        }
    }

    /// In line on the SPEED profile, out of line under `small` -- and C's is a
    /// MACRO, so the asymmetry is priced both ways.
    ///
    /// Our arm makes **111 calls** to this pair; the C arm has no
    /// `vTaskEnterCritical` symbol at all and 237 INLINE `csr` ops, because
    /// `portENTER_CRITICAL()` is `csrc mstatus, 8` plus a plain non-atomic
    /// `xCriticalNesting++`. Ours additionally saves and restores the previous
    /// interrupt state, which C never does (C unconditionally re-enables).
    ///
    /// `#[inline]` on the pair was measured on 2026-09-25: **+1,406 B** as
    /// written, and **+2,164 B** even cut down to C's exact semantics, and
    /// declined -- one body plus 111 `jal` beat 111 copies while there was ONE
    /// profile and the K3 flash row rode on it. Since 2026-10-02 the flash row
    /// is carried by the kernel's `small` profile (1.24x, inside the target),
    /// and the default is the speed profile. Re-priced 2026-10-03 on the
    /// shipped port (`bench/tick-work`, `--features real-port`): the opaque
    /// call is not just `mv`/`jal`/`ret` -- every queue and TCB field read
    /// before it is re-read and re-checked after it, because LLVM cannot see
    /// that the port touches only itself. In line, 13 rows fall by 284
    /// instructions: `peek_ok` 73 -> 41, `queue_roundtrip` 152 -> 120,
    /// `block_cycle` 947 -> 855, `scaffolding` 22 -> 13. Flash +1,934 B on the
    /// speed profile; under `small` (this crate's feature, which the flash
    /// profile turns on) nothing changes.
    #[cfg_attr(not(feature = "small"), inline)]
    fn enter_critical(&self) {
        let was = mask_interrupts();
        // Only the OUTERMOST section's state is kept: an inner mask reports
        // interrupts already off, and restoring that on the way out would
        // leave them off for good.
        if self.nesting.fetch_add(1, Ordering::Relaxed) == 0 {
            self.was_enabled.store(was, Ordering::Relaxed);
        }
    }

    /// See [`RiscvPort::enter_critical`] for when this is in line.
    ///
    /// The `exits` counter is read only by a trace sink, and removing it
    /// entirely measured **8 B** out of line, where the body costs ONCE. In
    /// line it is an `amoadd` per site; unpriced there.
    #[cfg_attr(not(feature = "small"), inline)]
    fn exit_critical(&self) {
        // One compare of the count as loaded, not a saturating decrement and
        // then a test of the result: two instructions fewer on both arms. A
        // stray exit still leaves the count at zero, on the outermost arm, as
        // the saturating form did.
        let n = self.nesting.load(Ordering::Relaxed);
        if n > 1 {
            self.nesting.store(n.wrapping_sub(1), Ordering::Relaxed);
        } else {
            self.nesting.store(0, Ordering::Relaxed);
            self.exits.fetch_add(1, Ordering::Relaxed);
            // Only ever written by `enter_critical`, from `mask_interrupts`.
            restore_interrupts(self.was_enabled.load(Ordering::Relaxed));
        }
    }

    #[inline]
    fn set_interrupt_mask_from_isr(&self) -> u32 {
        mask_interrupts()
    }

    #[inline]
    fn clear_interrupt_mask_from_isr(&self, saved: u32) {
        // Tested, where `exit_critical` writes unconditionally: this half runs
        // in handlers, where the mask was already set and the test is all it
        // costs (one instruction less than the write; one more when it was not).
        if saved != 0 {
            unmask_interrupts();
        }
    }

    #[inline]
    fn in_isr(&self) -> bool {
        // RISC-V has no equivalent of ARM's `IPSR`: a hart in a trap looks
        // like a hart with interrupts masked. This is therefore weaker than
        // the Cortex-M answer -- a task inside a critical section reads
        // `true` -- and it is safe in the direction that matters, because a
        // task taking the from-ISR half of an API is sound where the
        // reverse would not be.
        //
        // So the question is `mstatus.MIE`, not the nesting count: a trap
        // enters with the count at zero, and a handler that read `false` here
        // was sent down the task half, or refused the ISR one.
        interrupts_masked(&self.nesting)
    }

    #[inline]
    fn count_tick(&self) {
        self.note_tick();
    }

    #[inline]
    fn count_yield(&self) {
        self.yields.fetch_add(1, Ordering::Relaxed);
    }

    // Three instructions (`lw`, a high-word zero, `ret`) behind a call the
    // kernel makes from 45 sites. The profile is `lto = false`, so without
    // this attribute the body is not even a CANDIDATE for cross-crate
    // inlining, and each site pays `mv a0, sN` + `jal` to run it.
    #[inline]
    fn exits(&self) -> u64 {
        u64::from(self.exits.load(Ordering::Relaxed))
    }

    #[inline]
    fn idle(&self) {
        idle_wait();
    }
}

/// `wfi`: sleep until the next interrupt.
#[cfg(target_arch = "riscv32")]
#[expect(unsafe_code, reason = "the idle instruction")]
#[inline]
fn idle_wait() {
    // SAFETY: `wfi` is a hint; it cannot fault.
    unsafe {
        core::arch::asm!("wfi", options(nomem, nostack));
    }
}

#[cfg(not(target_arch = "riscv32"))]
#[inline]
fn idle_wait() {}
