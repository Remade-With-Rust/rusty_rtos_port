#![no_std]
//! `rusty_rtos_port-cortex-m` — the Kairos Cortex-M port.
//!
//! `rusty_rtos_port-core`'s docs name this crate as the place the assembly
//! lives: "the first-task start and the context switch ... the only crates
//! in the family with a fenced `unsafe` block." This is that crate for
//! ARMv7-M (Cortex-M3, M4, M7) and ARMv8-M mainline.
//!
//! # What a Cortex-M port is
//!
//! Five things, and FreeRTOS's `port.c` has exactly the same five:
//!
//! | FreeRTOS | here |
//! |---|---|
//! | `portENTER_CRITICAL` / `portEXIT_CRITICAL` | [`CortexMPort::enter_critical`] / [`CortexMPort::exit_critical`] |
//! | `portYIELD()` | [`CortexMPort::yield_now`] — sets PendSV pending |
//! | `xPortSysTickHandler` | [`tick`] |
//! | `pxPortInitialiseStack` | [`init_stack`] |
//! | `xPortPendSVHandler` | the `PendSV` symbol in [`switch`] |
//!
//! # The stack belongs to the port, not the kernel
//!
//! A Kairos TCB has no stack pointer, and that is deliberate: the kernel is
//! stackless by design — a blocking call keeps its locals in the TCB rather
//! than on a C stack, which is what lets the same kernel run the
//! conformance corpus on a host, on a simulator and on a chip. So the
//! *task's* stack is the port's business entirely, and this crate keeps the
//! saved stack pointers.
//!
//! The shape is FreeRTOS's `pxCurrentTCB`, narrowed to the one word that
//! matters: [`CURRENT_SP_SLOT`] holds the **address of the word** that holds
//! the running task's saved stack pointer. `PendSV` writes the outgoing
//! task's SP through it, asks the installed scheduler for the next task,
//! and reads the incoming one back through it.
//!
//! # Unsafe
//!
//! The workspace denies `unsafe_code`; every use here is fenced with
//! `#[expect(unsafe_code)]` and a justification, and they are all of two
//! kinds: reading or writing a core peripheral register, and the context
//! switch itself. See `UNSAFE.md`.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering, compiler_fence};

use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;

/// Kani proofs of the stack builder (hardening gate H-30).
#[cfg(kani)]
mod proofs;

/// Crate version, for manifests and logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// ------------------------------------------------------- core peripherals --

/// `SCB->ICSR`, the Interrupt Control and State Register.
const ICSR: *mut u32 = 0xE000_ED04 as *mut u32;
/// `ICSR.PENDSVSET`: request a PendSV.
const PENDSVSET: u32 = 1 << 28;

/// `SysTick->CTRL`, `->LOAD`, `->VAL`.
const SYST_CSR: *mut u32 = 0xE000_E010 as *mut u32;
const SYST_RVR: *mut u32 = 0xE000_E014 as *mut u32;
const SYST_CVR: *mut u32 = 0xE000_E018 as *mut u32;
/// Enable, tick interrupt, use the processor clock.
const SYST_ENABLE: u32 = 0b111;
/// Stopped, with the clock source left as it was. Clearing that bit as well
/// changes what a stopped counter reads on QEMU, and the C keeps it too.
#[cfg_attr(
    not(target_arch = "arm"),
    allow(dead_code, reason = "used only by the Arm-gated tickless path")
)]
const SYST_STOPPED: u32 = 0b110;
/// `SysTick->CTRL.COUNTFLAG`: set if the counter reached zero since this
/// register was last READ. Reading clears it, so it may only be read once
/// per decision, and the value has to be kept in a local.
#[cfg_attr(
    not(target_arch = "arm"),
    allow(dead_code, reason = "used only by the Arm-gated tickless path")
)]
const SYST_COUNTFLAG: u32 = 1 << 16;
/// `SysTick->LOAD` is 24 bits wide, and so is the largest sleep one
/// programming of it can buy.
#[cfg_attr(
    not(target_arch = "arm"),
    allow(dead_code, reason = "used only by the Arm-gated tickless path")
)]
const SYST_MAX_RELOAD: u32 = 0x00FF_FFFF;
/// `ICSR.PENDSTCLR`: drop a pending SysTick exception on the floor.
#[cfg_attr(
    not(target_arch = "arm"),
    allow(dead_code, reason = "used only by the Arm-gated tickless path")
)]
const PENDSTCLR: u32 = 1 << 25;
/// `ICSR.PENDSTSET`, read: a SysTick exception is pending.
#[cfg_attr(
    not(target_arch = "arm"),
    allow(dead_code, reason = "used only by the Arm-gated tickless path")
)]
const PENDSTSET: u32 = 1 << 26;

/// `SCB->SHPR3`, which holds the priorities of SysTick and PendSV.
const SHPR3: *mut u32 = 0xE000_ED20 as *mut u32;

// ------------------------------------------------------------ the switcher --

/// The address of the word holding the running task's saved stack pointer.
///
/// FreeRTOS calls this `pxCurrentTCB` and puts the SP first in the TCB so
/// the asm can use the pointer directly; the comment in `tasks.c` is
/// "THIS MUST BE THE FIRST MEMBER". Here the kernel's TCB has no stack at
/// all, so the port keeps the slot and this is its address.
///
/// `0` means "no task is running yet" and `PendSV` will not switch.
///
/// On a hard-float target bit 0 of the saved WORD (not of this address) marks a
/// task switched out with live FPU state; the pointer is the word with that bit
/// clear. A task built by [`init_stack`] has none.
pub static CURRENT_SP_SLOT: AtomicUsize = AtomicUsize::new(0);

/// What `PendSV` calls to choose the next task.
///
/// The application installs this with [`set_scheduler`]. It must set
/// [`CURRENT_SP_SLOT`] to the incoming task's SP slot; whatever it leaves
/// there is what runs next. It executes inside PendSV, so it must not
/// block and must not enable interrupts.
type Scheduler = extern "C" fn();

/// The installed [`Scheduler`], or `0` for none. `PendSV` reads it and calls it.
///
/// Only [`set_scheduler`] writes it, so a value that is not `0` is a function of
/// that type. The store there is the publication; the reader is an exception on
/// the same core, which needs no barrier to see it.
static SCHEDULER: AtomicUsize = AtomicUsize::new(0);

/// Install the function `PendSV` calls to pick the next task.
///
/// Call it once, before the first task starts.
pub fn set_scheduler(f: Scheduler) {
    SCHEDULER.store(f as usize, Ordering::SeqCst);
}

// The context switch. This is the whole reason the crate is allowed unsafe.
//
// It is FreeRTOS's `xPortPendSVHandler` with one difference: where that
// loads `pxCurrentTCB` (whose first member is the SP), this loads
// `CURRENT_SP_SLOT`, which IS the address of the SP word. The kernel's TCB
// has no stack pointer to be first member of.
//
// Callee-saved registers are the ones the exception frame does not carry:
// the hardware stacks r0-r3, r12, lr, pc and xPSR on entry, so r4-r11 are
// ours to save. A task's saved SP therefore points at its r4.
//
// # With an FPU
//
// On a hard-float target (`target_abi = "eabihf"`) two more things belong to
// the task, and this is FreeRTOS's `ARM_CM4F` port's answer to both:
//
// * `s16`-`s31` are callee-saved and the hardware does not stack them. They are
//   saved only when the task has used the FPU since it last left an exception,
//   which is what bit 4 of `EXC_RETURN` CLEAR says. (The store also makes the
//   core write out `s0`-`s15`, whose stacking it had deferred.)
// * that same bit says how big a frame the exception return pops: 26 words, not
//   8. So it is per task. FreeRTOS keeps the whole `EXC_RETURN` in a
//   seventeenth word; here it is bit 0 of the saved SP, which a word-aligned
//   pointer has to spare. That leaves `init_stack`'s sixteen words, and the
//   safety contract that names them, the same on every target, and it keeps the
//   security bits of an ARMv8-M `EXC_RETURN` whatever this exception came in
//   with.
//
// Witnessed by `firmware/mps2-an386-qemu-fpu`, which hangs without it.
#[cfg(target_arch = "arm")]
#[expect(unsafe_code, reason = "the context switch itself: see UNSAFE.md")]
mod pendsv {
    use super::{CURRENT_SP_SLOT, SCHEDULER};

    /// Push the outgoing task's registers below `r0`. Clobbers only the flags.
    #[cfg(not(target_abi = "eabihf"))]
    macro_rules! kairos_save {
        () => {
            "    stmdb r0!, {{r4-r11}}"
        };
    }
    #[cfg(target_abi = "eabihf")]
    macro_rules! kairos_save {
        () => {
            // The assembler does not see the target's FPU from module level.
            ".fpu fpv4-sp-d16
                 tst   lr, #0x10
                 beq   5f
                 stmdb r0!, {{r4-r11}}
             6:"
        };
    }

    /// Pop the incoming task's registers from `r0`. On an FPU it also takes the
    /// frame size out of bit 0 of `r0` and puts it into `lr`. Clobbers `r1`.
    #[cfg(not(target_abi = "eabihf"))]
    macro_rules! kairos_restore {
        () => {
            "    ldmia r0!, {{r4-r11}}"
        };
    }
    #[cfg(target_abi = "eabihf")]
    macro_rules! kairos_restore {
        () => {
            "    orr   lr, lr, #0x10
                 lsls  r1, r0, #31
                 bne   7f
                 ldmia r0!, {{r4-r11}}
             8:"
        };
    }

    /// The other halves of the two macros above, for a task with live FPU state:
    /// after the handler's return, so that a task without any runs straight
    /// through. As predicated instructions they cost every switch seven.
    #[cfg(not(target_abi = "eabihf"))]
    macro_rules! kairos_fpu_arms {
        () => {
            ""
        };
    }
    #[cfg(target_abi = "eabihf")]
    macro_rules! kairos_fpu_arms {
        () => {
            "5:
                 vstmdb r0!, {{s16-s31}}
                 stmdb r0!, {{r4-r11}}
                 orr   r0, r0, #1
                 b     6b
             7:
                 sub   r0, r0, #1
                 bic   lr, lr, #0x10
                 ldmia r0!, {{r4-r11}}
                 vldmia r0!, {{s16-s31}}
                 b     8b"
        };
    }

    core::arch::global_asm!(
        ".section .text.PendSV",
        ".global PendSV",
        ".thumb_func",
        ".type PendSV, %function",
        "PendSV:",
        // Nothing is running yet: the first task start pends a PendSV to get
        // itself onto the process stack, and there is no outgoing context.
        // r3 = the slot's address, r1 = the scheduler's; one load for both.
        "    ldrd  r1, r3, 9f",
        "    ldr   r2, [r3]",
        "    cbz   r2, 2f",
        "    mrs   r0, psp",
        "    isb",
        "    cbz   r0, 2f",
        // Save the outgoing task: r4-r11 below the hardware frame, then the
        // resulting SP into the slot r2 points at.
        kairos_save!(),
        "    str   r0, [r2]",
        "2:",
        // Ask the scheduler for the next task. It rewrites CURRENT_SP_SLOT.
        // With none installed the slot stands and the same task comes back.
        "    push  {{r3, lr}}",
        "    ldr   r1, [r1]",
        "    cbz   r1, 1f",
        "    blx   r1",
        "1:",
        "    pop   {{r3, lr}}",
        // Restore the incoming task.
        "    ldr   r2, [r3]",
        "    cbz   r2, 3f",
        "    ldr   r0, [r2]",
        "    cbz   r0, 3f",
        kairos_restore!(),
        "    msr   psp, r0",
        "    isb",
        "3:",
        "    bx    lr",
        kairos_fpu_arms!(),
        ".p2align 2",
        "9:  .word {scheduler}, {slot}",
        slot = sym CURRENT_SP_SLOT,
        scheduler = sym SCHEDULER,
    );
}

/// Build a fresh task stack so that returning from an exception into it
/// enters `entry(arg)`.
///
/// `pxPortInitialiseStack`. `top` is one past the highest usable word of
/// the task's stack; the answer is the value to put in the task's SP slot.
///
/// `unsafe` because it writes sixteen words below a pointer it cannot check.
/// It was a safe `fn` through 0.2.1, which let safe code hand it any address
/// and corrupt memory with no `unsafe` in sight -- unsound, found by the
/// hardening audit of 2026-10-01. The doc then also promised that "a stack
/// too small to hold a frame answers `top` unchanged"; nothing checked that,
/// and nothing can, given only a pointer.
///
/// # Safety
///
/// `top`, rounded down to 8 bytes, must be one past a writable region of at
/// least sixteen `usize` words that is not otherwise in use and outlives the
/// task: every write lands in `[aligned_top - 16 words, aligned_top)`.
///
/// # Panics
///
/// Never.
#[expect(
    unsafe_code,
    reason = "writes the initial frame through a pointer it cannot check"
)]
#[must_use]
pub unsafe fn init_stack(top: *mut usize, entry: extern "C" fn(usize) -> !, arg: usize) -> usize {
    // The exception frame the hardware pops, high address first:
    //   xPSR, PC, LR, R12, R3, R2, R1, R0
    // then our eight callee-saved words below it.
    const FRAME: usize = 8 + 8;
    // SAFETY: the contract above -- `top` rounded down is one past at least
    // FRAME writable words. Every write below is within
    // `aligned_top[-FRAME .. aligned_top]`, and the pointer is only ever
    // formed by offsetting inside that range.
    #[expect(unsafe_code, reason = "writing the initial exception frame")]
    unsafe {
        // The frame must be 8-byte aligned on entry, per AAPCS.
        let sp = (top as usize) & !0x7usize;
        let w = |sp: usize, i: usize, v: usize| {
            // one word below `sp`, counting up from 1
            // Plain writes, as the C's: this is ordinary memory the caller can
            // still reach, and they may be stored two at a time.
            let p = (sp as *mut usize).wrapping_sub(i);
            core::ptr::write(p, v);
        };
        w(sp, 1, 0x0100_0000); // xPSR: Thumb bit, nothing else
        let entry_addr = entry as extern "C" fn(usize) -> ! as usize;
        w(sp, 2, entry_addr & !1); // PC, with the Thumb bit cleared
        let exit_addr = task_exited as extern "C" fn() -> ! as usize;
        w(sp, 3, exit_addr); // LR: where a returning task lands
        w(sp, 4, 0); // R12
        w(sp, 5, 0); // R3
        w(sp, 6, 0); // R2
        w(sp, 7, 0); // R1
        w(sp, 8, arg); // R0, the task's argument
        for i in 9..=16 {
            w(sp, i, 0); // R11..R4
        }
        // The frame is in memory before the caller can publish it: a switch may
        // come from a handler, with no yield in this task to order the two.
        compiler_fence(Ordering::SeqCst);
        sp.wrapping_sub(FRAME.wrapping_mul(core::mem::size_of::<usize>()))
    }
}

/// Where a task that returns from its entry function lands.
///
/// A FreeRTOS task must not return; the C port sends it to
/// `prvTaskExitError`, which traps. This does the same and says so.
extern "C" fn task_exited() -> ! {
    // Masking first, so the trap cannot be preempted into something that
    // hides it.
    disable_interrupts();
    loop {
        compiler_fence(Ordering::SeqCst);
    }
}

// -------------------------------------------------------------- primitives --

#[cfg(target_arch = "arm")]
#[inline]
fn disable_interrupts() {
    // SAFETY: `cpsid i` only sets PRIMASK. It cannot fault and touches no
    // memory; the compiler fence keeps the section's accesses inside it.
    #[expect(unsafe_code, reason = "PRIMASK is the critical section")]
    unsafe {
        core::arch::asm!("cpsid i", options(nomem, nostack, preserves_flags));
    }
    compiler_fence(Ordering::SeqCst);
}

/// Off ARM there is no PRIMASK. The fence is kept so the ordering this
/// function promises still holds for anything the host build does with it.
#[cfg(not(target_arch = "arm"))]
#[inline]
fn disable_interrupts() {
    compiler_fence(Ordering::SeqCst);
}

#[cfg(target_arch = "arm")]
#[inline]
fn enable_interrupts() {
    compiler_fence(Ordering::SeqCst);
    // SAFETY: as `disable_interrupts`.
    #[expect(unsafe_code, reason = "PRIMASK is the critical section")]
    unsafe {
        core::arch::asm!("cpsie i", options(nomem, nostack, preserves_flags));
    }
}

#[cfg(not(target_arch = "arm"))]
#[inline]
fn enable_interrupts() {
    compiler_fence(Ordering::SeqCst);
}

#[cfg(target_arch = "arm")]
#[inline]
#[must_use]
fn primask() -> u32 {
    let r: u32;
    // SAFETY: `mrs` from PRIMASK is a read of a core register.
    #[expect(unsafe_code, reason = "reading PRIMASK")]
    unsafe {
        core::arch::asm!("mrs {}, PRIMASK", out(reg) r, options(nomem, nostack, preserves_flags));
    }
    r
}

/// Off ARM: "interrupts were enabled", which is the answer that makes the
/// restore in `clear_interrupt_mask_from_isr` a no-op.
#[cfg(not(target_arch = "arm"))]
#[inline]
#[must_use]
const fn primask() -> u32 {
    0
}

#[cfg(target_arch = "arm")]
#[inline]
#[must_use]
fn ipsr() -> u32 {
    let r: u32;
    // SAFETY: `mrs` from IPSR is a read of a core register.
    #[expect(unsafe_code, reason = "reading IPSR to answer in_isr")]
    unsafe {
        core::arch::asm!("mrs {}, IPSR", out(reg) r, options(nomem, nostack, preserves_flags));
    }
    r
}

/// Off ARM there is no exception context to be in.
#[cfg(not(target_arch = "arm"))]
#[inline]
#[must_use]
const fn ipsr() -> u32 {
    0
}

/// Off ARM there are no core peripherals to write, and writing to a
/// made-up address would be exactly the unsound thing this crate exists to
/// keep in one place. So the host build drops the write.
#[cfg(not(target_arch = "arm"))]
#[inline]
fn write_reg(_addr: *mut u32, _value: u32) {}

/// As [`write_reg`], and for the same reason the host build reads nothing.
/// Every caller treats zero as "decline", so a host build declines.
#[cfg(not(target_arch = "arm"))]
#[allow(
    dead_code,
    reason = "its callers today are all on the Arm-gated tickless path"
)]
#[inline]
#[must_use]
fn read_reg(_addr: *mut u32) -> u32 {
    0
}

#[cfg(target_arch = "arm")]
#[inline]
#[must_use]
fn read_reg(addr: *mut u32) -> u32 {
    // SAFETY: as `write_reg` -- a fixed, always-mapped core peripheral.
    #[expect(unsafe_code, reason = "core peripheral read")]
    unsafe {
        core::ptr::read_volatile(addr)
    }
}

#[cfg(target_arch = "arm")]
#[inline]
fn write_reg(addr: *mut u32, value: u32) {
    // SAFETY: every caller passes one of the core peripheral addresses
    // above, which are fixed by the architecture and always mapped on an
    // ARMv7-M part.
    #[expect(unsafe_code, reason = "core peripheral write")]
    unsafe {
        core::ptr::write_volatile(addr, value);
    }
}

// -------------------------------------------------------------------- port --

/// The Cortex-M port.
///
/// Critical sections are PRIMASK with a nesting count, which is FreeRTOS's
/// `uxCriticalNesting` exactly. The C port on this core uses BASEPRI so
/// that interrupts above `configMAX_SYSCALL_INTERRUPT_PRIORITY` stay live
/// through a critical section; this port masks all of them. That is the
/// safer default and the smaller claim — a BASEPRI variant is a later
/// increment and belongs with the interrupt-priority policy, not before it.
/// The counters are atomics, not `Cell`s, for two reasons that are the
/// same reason: the tick counter is written from inside `SysTick` while a
/// task may be reading it, and a port has to be a `static` to be reachable
/// from an exception handler at all — which needs `Sync`.
///
/// They are `AtomicU32` and not `AtomicU64` because **ARMv7-M has no
/// 64-bit atomics**. That is the same constraint that cost `rusty_zstd`
/// and `rusty_erasure-core` their bare-metal builds (`build-me-bare`), met
/// here from the other side: a counter that cannot be atomic on the target
/// must not be 64 bits wide.
#[derive(Debug, Default)]
pub struct CortexMPort {
    nesting: AtomicU32,
    yields: AtomicU32,
    ticks: AtomicU32,
    /// PRIMASK as it was when the OUTERMOST critical section was entered.
    ///
    /// Without this, [`Port::exit_critical`] ends its outermost section
    /// with an unconditional `cpsie i`, which enables interrupts even when
    /// the caller had masked them itself and the kernel call was nested
    /// *inside* that mask. The two ISR-side entry points a few lines below
    /// have always saved and restored the mask; this is the same
    /// discipline, and its absence here was a real defect -- see
    /// `exit_critical`.
    saved_primask: AtomicU32,
}

impl CortexMPort {
    /// A port with nothing counted yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nesting: AtomicU32::new(0),
            yields: AtomicU32::new(0),
            ticks: AtomicU32::new(0),
            saved_primask: AtomicU32::new(0),
        }
    }

    /// Ticks delivered so far.
    #[must_use]
    pub fn tick_count(&self) -> u64 {
        u64::from(self.ticks.load(Ordering::Relaxed))
    }

    /// `portYIELD()` calls so far.
    #[must_use]
    pub fn yield_count(&self) -> u64 {
        u64::from(self.yields.load(Ordering::Relaxed))
    }

    /// Count a tick the SysTick handler delivered.
    pub fn note_tick(&self) {
        self.ticks.fetch_add(1, Ordering::Relaxed);
    }
}

impl Port for CortexMPort {
    /// This port SWITCHES STACKS, so the kernel must not commit a switch at
    /// the point of the yield.
    ///
    /// `yield_now` can only pend a `PendSV`; the registers and the stack
    /// move when that exception is taken. Between the two, code runs as a
    /// task the kernel would already have moved on from -- and a blocking
    /// call in that gap parks the wrong task.
    ///
    /// `mps2-an385-qemu-preempt` measured the exposure before this was set:
    /// the window opened on 199 of 200 rounds, and the harmful sub-case --
    /// blocking inside it -- happened once and was rescued by the call's own
    /// timeout. Rare is not safe, and `PendSV` already calls
    /// `Kernel::switch_context` itself, so the decision and the swap were
    /// always meant to be one step.
    const COMMITS_SWITCH: bool = true;

    #[inline]
    fn yield_now(&self) {
        // No counter here: `Kernel::port_yield` calls `count_yield` just
        // before this, and counting in both places doubles every yield.
        pend_switch();
    }

    #[inline]
    fn yield_from_isr(&self, woken: Woken) {
        if woken == Woken::YES {
            self.yields.fetch_add(1, Ordering::Relaxed);
            pend_switch();
        }
    }

    /// In line on the speed profile and out of line under `small`, as the
    /// RISC-V port's pair is; its `enter_critical` prices both.
    #[cfg_attr(not(feature = "small"), inline)]
    fn enter_critical(&self) {
        // Read PRIMASK BEFORE masking, and keep it only for the outermost
        // entry: that is the state `exit_critical` has to put back.
        let was = primask();
        disable_interrupts();
        // A load and a store, not `fetch_add`: interrupts are masked, so nothing
        // can come between them, and an atomic add on this ISA is a loop.
        let n = self.nesting.load(Ordering::Relaxed);
        self.nesting.store(n.wrapping_add(1), Ordering::Relaxed);
        if n == 0 {
            self.saved_primask.store(was, Ordering::Relaxed);
        }
    }

    /// See [`CortexMPort::enter_critical`] for when this is in line.
    #[cfg_attr(not(feature = "small"), inline)]
    fn exit_critical(&self) {
        // Interrupts are already masked here, so the read-modify-write
        // needs no atomicity of its own; `Relaxed` is enough and the
        // ordering that matters is the `cpsie` below.
        let n = self.nesting.load(Ordering::Relaxed);
        if n > 1 {
            self.nesting.store(n.wrapping_sub(1), Ordering::Relaxed);
            return;
        }
        self.nesting.store(0, Ordering::Relaxed);
        if self.saved_primask.load(Ordering::Relaxed) & 1 == 0 {
            // RESTORE, do not enable. An unconditional `cpsie i` here is a
            // defect, and a subtle one: a kernel call made from inside a
            // caller's own masked region ends that region early, silently,
            // in the middle of the caller.
            //
            // `mps2-an385-qemu-capi` paid for this one. `xTaskCreate` masks
            // interrupts around "create the task" plus "give it a stack",
            // because a task that is schedulable without a stack is one a
            // `PendSV` can pick and run at `SP = 0`. The kernel's own
            // `create_task` takes a critical section internally; its exit
            // unmasked interrupts inside that supposedly-atomic pair, the
            // pending `PendSV` fired between the two halves, and the new
            // task was scheduled before it had anywhere to run. The demo
            // faulted to `pc = 0` roughly 360 ticks later, in a DIFFERENT
            // task, on a stack it did not own.
            //
            // `set_interrupt_mask_from_isr` / `clear_interrupt_mask_from_isr`
            // a few lines below have always done it this way. The two pairs
            // disagreeing was the tell.
            enable_interrupts();
        }
    }

    #[inline]
    fn set_interrupt_mask_from_isr(&self) -> u32 {
        let saved = primask();
        disable_interrupts();
        saved
    }

    #[inline]
    fn clear_interrupt_mask_from_isr(&self, saved: u32) {
        if saved & 1 == 0 {
            enable_interrupts();
        }
    }

    fn in_isr(&self) -> bool {
        ipsr() != 0
    }

    fn idle(&self) {
        // `wfi` is the C port's idle: sleep until the next interrupt.
        #[cfg(target_arch = "arm")]
        {
            // SAFETY: `wfi` is a hint instruction; it cannot fault.
            #[expect(unsafe_code, reason = "the idle instruction")]
            unsafe {
                core::arch::asm!("wfi", options(nomem, nostack, preserves_flags));
            }
        }
    }

    /// `vPortSuppressTicksAndSleep`, delegated to [`suppress_ticks_and_sleep`]
    /// so the register work sits beside the rest of the SysTick map rather
    /// than in a trait impl.
    fn suppress_ticks_and_sleep(&self, expected_idle_ticks: u64) -> u64 {
        suppress_ticks_and_sleep(expected_idle_ticks)
    }

    fn count_tick(&self) {
        self.note_tick();
    }

    fn count_yield(&self) {
        self.yields.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn enter_critical_from_isr(&self) -> u32 {
        self.set_interrupt_mask_from_isr()
    }

    #[inline]
    fn exit_critical_from_isr(&self, mask: u32) {
        self.clear_interrupt_mask_from_isr(mask);
    }
}

/// Request a context switch at the next opportunity: set PendSV pending.
///
/// `portYIELD()`. PendSV is configured lowest-priority, so it runs when
/// every other exception has finished — which is what makes a switch
/// requested from an ISR happen on the way out of it.
///
/// A compiler barrier on both sides. The switch happens inside this call, so
/// what the task wrote before it must be in memory for whoever runs next, and
/// what it reads after it must be read again. A volatile write orders neither:
/// without the fences a plain write before a yield was dropped because another
/// one followed it (`firmware/mps2-an385-qemu-switch`).
#[inline]
pub fn pend_switch() {
    compiler_fence(Ordering::SeqCst);
    write_reg(ICSR, PENDSVSET);
    // The barriers the ARM ARM asks for after a write that changes
    // exception state.
    #[cfg(target_arch = "arm")]
    {
        // SAFETY: `dsb` and `isb` are barriers. They cannot fault, touch
        // no memory, and change no register the compiler is tracking.
        #[expect(unsafe_code, reason = "the architectural barriers after PENDSVSET")]
        unsafe {
            core::arch::asm!("dsb", "isb", options(nomem, nostack, preserves_flags));
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Put PendSV and SysTick at the lowest exception priority, as the C port
/// does, so neither ever preempts an application interrupt.
pub fn set_exception_priorities() {
    // SHPR3: byte 2 is SysTick, byte 3 is PendSV. Lowest priority is all
    // ones, and it is the same on every implemented priority width.
    write_reg(SHPR3, 0xFFFF_0000);
}

/// Start the tick at `reload + 1` processor cycles, and enable it.
///
/// `configSETUP_TICK_INTERRUPT`. The caller works out the reload from its
/// own clock; this crate does not guess a clock rate.
pub fn start_tick(reload: u32) {
    TICK_RELOAD.store(reload, Ordering::Relaxed);
    write_reg(SYST_RVR, reload);
    write_reg(SYST_CVR, 0);
    write_reg(SYST_CSR, SYST_ENABLE);
}

/// The reload [`start_tick`] was last given.
///
/// `vPortSuppressTicksAndSleep` needs to know how many processor cycles one
/// tick is, and this crate deliberately does not guess a clock rate -- the
/// caller works the reload out from its own. So rather than make a port ask
/// for the number a second time (two places to get it wrong, and the C has
/// exactly this bug class in `configSYSTICK_CLOCK_HZ`), the tick source
/// records what it was set to and the sleep reads it back.
///
/// Zero means the tick was never started, and the sleep declines.
static TICK_RELOAD: AtomicU32 = AtomicU32::new(0);

/// Stop the tick.
pub fn stop_tick() {
    write_reg(SYST_CSR, 0);
}

/// `vPortSuppressTicksAndSleep`: sleep through up to `expected_idle_ticks`
/// of them and report how many actually passed.
///
/// The kernel has already established that nothing is runnable for that
/// long and has suspended the scheduler; this reprograms SysTick for one
/// long interval, waits, and hands back the number of WHOLE ticks the
/// interval covered, which the kernel winds its own clock forward by.
/// Zero declines, and every path that cannot account for the time exactly
/// takes it.
///
/// # Two things this gets right, because getting them wrong loses a wake
///
/// **It sleeps to a tick BOUNDARY, not for a whole number of ticks.** The
/// window is what is left of the tick we are standing in, plus `want - 1`
/// whole ones; sleeping `want` whole ticks from here would shift every later
/// tick by a fraction of one, for ever. However the sleep ends, the counter is
/// restarted for what is LEFT of the tick it ended in (`resume_tick`). It used
/// to restart a full one, and a device often woken early ran slow by up to a
/// tick a wake (`firmware/mps2-an385-qemu-tickphase`). What is still lost is the
/// few dozen cycles in which the counter is stopped.
///
/// **It clears the pending SysTick before returning.** The caller holds
/// PRIMASK, so the exception was never taken -- but it is pending, and the
/// moment the mask drops it would be delivered and the kernel would count a
/// tick it has just been told about. `PENDSTCLR` is the difference between
/// suppressing ticks and deferring them.
///
/// # Callers
///
/// Must hold PRIMASK. `wfi` still wakes on a pending enabled interrupt with
/// interrupts masked -- that is the C port's idiom, and it is what lets this
/// function do the accounting rather than a handler.
#[cfg(target_arch = "arm")]
#[must_use]
pub fn suppress_ticks_and_sleep(expected_idle_ticks: u64) -> u64 {
    let reload = TICK_RELOAD.load(Ordering::Relaxed);
    // The tick was never started, so there is no geometry to sleep by.
    if reload == 0 || expected_idle_ticks == 0 {
        return 0;
    }
    // `start_tick(reload)` fires every `reload + 1` cycles.
    let per_tick = reload.saturating_add(1);
    // One programming of a 24-bit LOAD buys this many whole ticks.
    let ceiling = SYST_MAX_RELOAD.checked_div(per_tick).unwrap_or(0);
    let want = expected_idle_ticks.min(u64::from(ceiling));
    let want = u32::try_from(want).unwrap_or(0);
    if want == 0 {
        return 0;
    }

    // Stop the counter. Whatever is left of the tick we are standing in is what
    // the next tick is still owed, on every path out of here.
    write_reg(SYST_CSR, SYST_STOPPED);
    let left = read_reg(SYST_CVR) & SYST_MAX_RELOAD;

    // A tick is already owed, or we are exactly on a boundary with nothing left
    // to measure from. Sleeping through an owed tick would lose it, so decline
    // and let the handler deliver it.
    //
    // The pending bit, not COUNTFLAG: that one stays set from the last ordinary
    // tick, which nobody reads it after, and declined the first sleep of every
    // idle period.
    if read_reg(ICSR) & PENDSTSET != 0 || left == 0 {
        resume_tick(if left == 0 { per_tick } else { left }, reload);
        return 0;
    }

    // `want <= SYST_MAX_RELOAD / per_tick` and `left < per_tick`, so the sum
    // fits in the LOAD register. The clamp is the register's width speaking,
    // not an argument about the caller.
    let whole = want.saturating_sub(1).saturating_mul(per_tick);
    let total = left.saturating_add(whole).min(SYST_MAX_RELOAD);
    // Never zero, which would stop the counter and sleep for ever.
    write_reg(SYST_RVR, total.saturating_sub(1).max(1));
    write_reg(SYST_CVR, 0);
    write_reg(SYST_CSR, SYST_ENABLE);

    {
        // SAFETY: a barrier pair around a hint instruction. None of the three
        // can fault, none touches memory, and none changes a register the
        // compiler is tracking.
        #[expect(unsafe_code, reason = "the tickless sleep")]
        unsafe {
            core::arch::asm!(
                "dsb",
                "wfi",
                "isb",
                options(nomem, nostack, preserves_flags)
            );
        }
    }

    // Stop it, and only then ask whether it went through zero. Reading COUNTFLAG
    // clears it and writing this register does not, so in the other order a count
    // that reached zero between the two was seen by neither, and the whole sleep
    // was lost from the clock. The C stops it first for the same reason.
    write_reg(SYST_CSR, SYST_STOPPED);
    let woke = read_reg(SYST_CSR);
    let remaining = read_reg(SYST_CVR) & SYST_MAX_RELOAD;
    let expired = woke & SYST_COUNTFLAG != 0;
    let (ticks, next) = account(left, total, per_tick, remaining, expired);

    // The suppressed ticks must not ALSO arrive as an exception the instant
    // the caller drops PRIMASK; the kernel is about to be told about them.
    write_reg(ICSR, PENDSTCLR);
    resume_tick(next, reload);

    u64::from(ticks.min(want))
}

/// Start the counter so that the next tick is `next` cycles away and the ones
/// after it are `reload + 1` apart.
///
/// This is how the C's `vPortSuppressTicksAndSleep` restarts too: the second
/// write to LOAD is taken up when the counter next reaches zero. The first load
/// happens a clock after the enable, so that write has to wait for it; QEMU shows
/// the short tick lost when it does not.
#[cfg(target_arch = "arm")]
fn resume_tick(next: u32, reload: u32) {
    write_reg(SYST_RVR, next.saturating_sub(1).max(1));
    write_reg(SYST_CVR, 0);
    write_reg(SYST_CSR, SYST_ENABLE);
    // A clock or two. Bounded, because a hang here would be a far worse fault
    // than one long tick.
    for _ in 0..8 {
        if read_reg(SYST_CVR) & SYST_MAX_RELOAD != 0 {
            break;
        }
    }
    write_reg(SYST_RVR, reload);
}

/// What a sleep that began `left` cycles before a tick boundary amounted to: the
/// whole ticks that passed, and the cycles to the next boundary.
///
/// `total` is the window the counter was given, `remaining` what it read after
/// the wake, and `expired` whether it had been through zero, in which case it
/// has started on a second window and `remaining` counts from there.
///
/// Only COMPLETED ticks are reported: a part-tick would wind the kernel's clock
/// past a wake time. The part goes into the second number, so an early wake
/// costs the clock nothing.
#[cfg(any(target_arch = "arm", test))]
fn account(left: u32, total: u32, per_tick: u32, remaining: u32, expired: bool) -> (u32, u32) {
    // A counter that reads zero has just been started or has just finished.
    let ran = if remaining == 0 {
        0
    } else {
        total.saturating_sub(remaining)
    };
    let elapsed = if expired {
        total.saturating_add(ran)
    } else {
        ran
    };
    match elapsed.checked_sub(left) {
        None => (0, left.saturating_sub(elapsed)),
        Some(after) => {
            let into = after.checked_rem(per_tick).unwrap_or(0);
            let whole = after.checked_div(per_tick).unwrap_or(0);
            (whole.saturating_add(1), per_tick.saturating_sub(into))
        }
    }
}

/// Off ARM there is no SysTick to reprogram and no `wfi` to wait on, so the
/// only honest answer is to decline. See the ARM definition for the
/// contract.
#[cfg(not(target_arch = "arm"))]
#[must_use]
pub fn suppress_ticks_and_sleep(_expected_idle_ticks: u64) -> u64 {
    0
}

/// What a `SysTick` handler should call: count the tick and, if the
/// scheduler wants a switch, pend one.
#[inline]
pub fn tick(port: &CortexMPort, switch_required: bool) {
    port.note_tick();
    if switch_required {
        pend_switch();
    }
}

/// Start the first task.
///
/// `vPortStartFirstTask`. Sets the process stack pointer from the slot
/// [`CURRENT_SP_SLOT`] names, switches to it, and returns into the task
/// through a PendSV. Never returns.
///
/// # Safety
/// [`CURRENT_SP_SLOT`] must already name a slot holding a stack built by
/// [`init_stack`], and a scheduler must be installed.
#[cfg(target_arch = "arm")]
#[expect(unsafe_code, reason = "the first-task start switches stacks")]
pub unsafe fn start_first_task() -> ! {
    set_exception_priorities();
    // Use the process stack for tasks, keeping the main stack for
    // exceptions, which is what CONTROL.SPSEL selects.
    //
    // SAFETY: the caller's contract, stated on this function, is that
    // `CURRENT_SP_SLOT` names a slot holding a stack built by
    // `init_stack` and that a scheduler is installed. Given that, every
    // load below is of a word this crate wrote, and the frame popped is
    // the one `init_stack` laid out. It never returns, so it cannot leave
    // the caller's stack in a state anything observes.
    unsafe {
        core::arch::asm!(
            // psp = *(*CURRENT_SP_SLOT), then step over the r4-r11 we did
            // not really save for a task that has never run.
            "ldr  r0, [{slot}]",
            "ldr  r0, [r0]",
            "adds r0, #32",
            "msr  psp, r0",
            "isb",
            "movs r0, #2",
            "msr  control, r0",   // SPSEL = 1: threads run on the PSP
            "isb",
            "cpsie i",
            "pop  {{r0-r3}}",     // R0-R3 of the frame
            "pop  {{r4}}",        // R12
            "pop  {{r5}}",        // LR
            "pop  {{r6}}",        // PC
            "add  sp, #4",        // xPSR
            "mov  lr, r5",
            // The stacked PC has bit 0 CLEAR, because that is what the
            // architecture wants of an exception frame. `bx` wants it SET:
            // a clear bit 0 asks for ARM state, which an M-profile core
            // does not have, and the result is a UsageFault that presents
            // as a task that simply never starts.
            "orr  r6, r6, #1",
            "bx   r6",
            slot = in(reg) CURRENT_SP_SLOT.as_ptr(),
            options(noreturn),
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "a test: an overflow panics, which is a failure report"
)]
mod tests {
    use super::account;

    /// A sleep, simulated a cycle at a time: the counter, the ticks a clock that
    /// never stopped would have delivered, and the distance to its next one.
    fn walk(left: u32, total: u32, per_tick: u32, wake_at: u32) -> ((u32, u32), (u32, u32)) {
        let (mut count, mut expired) = (total, false);
        let (mut to_tick, mut ticks) = (left, 0);
        for _ in 0..wake_at {
            count -= 1;
            if count == 0 {
                expired = true;
            }
            to_tick -= 1;
            if to_tick == 0 {
                ticks += 1;
                to_tick = per_tick;
            }
            // The cycle after zero reloads.
            if count == 0 {
                count = total;
            }
        }
        // At a full window the register still reads zero.
        let remaining = if count == total { 0 } else { count };
        (
            account(left, total, per_tick, remaining, expired),
            (ticks, to_tick),
        )
    }

    /// Every wake in a window of three ticks, from every place in the first: the
    /// ticks reported are those that passed, and the next one is where it was.
    #[test]
    fn a_sleep_costs_the_clock_nothing_wherever_it_ends() {
        const PER_TICK: u32 = 12;
        for left in 1..=PER_TICK {
            let total = left + 2 * PER_TICK;
            for wake_at in 0..total + PER_TICK {
                let (got, want) = walk(left, total, PER_TICK, wake_at);
                assert_eq!(got, want, "left {left}, woken after {wake_at}");
            }
        }
    }
}

// There is deliberately NO non-ARM `start_first_task`. A stub would have
// to panic or hang, and this crate may do neither; and nothing off ARM can
// call it meaningfully anyway. Its absence is the honest signature: a host
// build of this crate compiles, and a host build that tried to start a
// task would not.
