//! The Kairos kernel behind `esp-radio-rtos-driver` 0.4.1.
//!
//! Five traits, and they divide sharply into two halves.
//!
//! # The half our kernel supplies directly
//!
//! `SchedulerImplementation` is what the radio actually wants replaced:
//! tasks, priorities, yields, sleeps and a clock. Every one of those is a
//! `Kernel` call, and the switch is `rusty_rtos_port-xtensa`'s.
//!
//! # The half the adapter has to build
//!
//! Queues and semaphores cannot be mapped onto the kernel's, and the reason
//! is structural rather than a missing feature:
//!
//! | | the driver wants | the kernel has |
//! |---|---|---|
//! | item | `*const u8`, arbitrary `item_size` | `u64` — `slots: [u64; SLOTS]` |
//! | handle | a `NonNull` the impl allocates | an index into a fixed arena |
//! | count | created on demand | `MAX_QUEUES`, a const generic |
//!
//! So the payload lives in a heap buffer this module owns, and the kernel
//! supplies only the **blocking**: a bounded buffer guarded by two counting
//! semaphores, which is the textbook construction and uses nothing the
//! corpus does not already prove against C FreeRTOS every day.
//!
//! # How a STACKED task blocks on a STACKLESS kernel
//!
//! This is the join that looked impossible and is not. `Kernel::semaphore_take`
//! answers `Blocked::Blocked`, documented as *"leave the program counter where
//! it is and make the same call again when the task next runs."* That is a
//! **retry** protocol, and a retry protocol serves both shapes of task:
//!
//! * a stackless corpus task returns to its runner, which re-enters it;
//! * a radio task — which owns a stack — loops and yields, and the context
//!   switch resumes it inside the very same call.
//!
//! [`block_on`] is that loop. The kernel's own bookkeeping carries the
//! timeout across retries, exactly as it does for the corpus.

use core::ffi::c_void;
use core::ptr::NonNull;

use alloc::alloc::{alloc, dealloc};
use alloc::boxed::Box;
use core::alloc::Layout;

use esp_radio_rtos_driver::queue::{QueueImplementation, QueuePtr};
use esp_radio_rtos_driver::semaphore::{SemaphoreImplementation, SemaphoreKind, SemaphorePtr};
use esp_radio_rtos_driver::timer::{TimerImplementation, TimerPtr};
use esp_radio_rtos_driver::wait_queue::{WaitQueueImplementation, WaitQueuePtr};
use esp_radio_rtos_driver::{SchedulerImplementation, ThreadPtr};

use rusty_rtos_core::handle::{QueueHandle, TaskHandle};

use crate::SLOT_CAPACITY as MAX_TASKS;
use crate::port::{Context, new_task_context};
use crate::{Blocked, Critical, KernelOps, host, with_kernel};

/// Microseconds to ticks, rounding **up**.
///
/// Up, because a radio that asked to wait 1,500 µs and was woken at 1,000
/// has been given a wrong answer, where one woken at 2,000 has merely been
/// given a slow one. The rounding is a real fidelity limit of the tick rate,
/// not of this function.
///
/// The rate comes from the host. It was a `const US_PER_TICK: u64 = 1_000`
/// when this lived inside one firmware, which is precisely the kind of baked
/// geometry that made the glue unconsumable: a consumer on a 100 Hz tick
/// would have got timeouts ten times too short, silently, with every type
/// checking out.
fn ticks_from_us(us: u64) -> u64 {
    // A zero rate reads as 1 Hz, as `max(1)` did here before the lints.
    let us_per_tick = 1_000_000u64
        .checked_div(u64::from(host().tick_hz()))
        .unwrap_or(1_000_000);
    us.div_ceil(us_per_tick.max(1))
}

/// A deadline in absolute microseconds turned into a relative tick count.
fn ticks_until(deadline_us: Option<u64>) -> u64 {
    match deadline_us {
        None => u64::MAX,
        Some(deadline) => ticks_from_us(deadline.saturating_sub(host().now_us())),
    }
}

/// Drive a kernel call that may block until it completes or fails.
///
/// See the module docs: `Blocked::Blocked` means "call me again when this task
/// next runs", so a stacked task yields and calls again.
fn block_on<F>(mut call: F) -> bool
where
    F: FnMut(&mut dyn KernelOps) -> Option<Blocked>,
{
    loop {
        // The kernel lock is NEVER held across the yield. Taking it, making
        // one call and dropping it is what keeps the switch legal.
        match with_kernel(&mut call) {
            Some(Blocked::Completed) => return true,
            Some(Blocked::Blocked) => host().yield_and_switch(),
            None => return false,
        }
    }
}

/// A create the radio driver cannot be told failed.
///
/// `esp-radio-rtos-driver`'s `create` functions return `NonNull`: there is no
/// failure path, and the closed C driver uses whatever it is handed. Through
/// 0.2.1 every failure here returned `NonNull::dangling()`, which the driver
/// then read and wrote through -- undefined behaviour on an out-of-memory or
/// a full kernel arena. Halting is what Rust's own allocation failure does,
/// and it is deterministic where the dangling pointer was not. Found by the
/// hardening audit of 2026-10-01.
#[cold]
#[inline(never)]
#[expect(
    clippy::panic,
    reason = "the driver's create functions have no failure path; a named halt is the only honest answer"
)]
fn exhausted(what: &'static str) -> ! {
    panic!("esp-radio adapter: could not create {what}, and the radio driver has no failure path")
}

// ----------------------------------------------------------- diagnostics --

/// What the radio's INTERRUPT side asked of the adapter, and how much of it
/// was refused. Relaxed counters, read only by a firmware's report: the
/// interrupt half of the seam is the half a task-driven test never reaches,
/// and "the radio transmits but never receives" is exactly the symptom of it
/// failing quietly.
pub mod isr_stats {
    use core::sync::atomic::AtomicU32;
    /// `try_send_to_back_from_isr` calls, and how many found the queue full.
    pub static QUEUE_SENDS: AtomicU32 = AtomicU32::new(0);
    /// Of [`QUEUE_SENDS`], how many found the queue full.
    pub static QUEUE_FULL: AtomicU32 = AtomicU32::new(0);
    /// `try_give_from_isr` calls, and how many the kernel refused.
    pub static SEM_GIVES: AtomicU32 = AtomicU32::new(0);
    /// Of [`SEM_GIVES`], how many the kernel refused.
    pub static SEM_REFUSED: AtomicU32 = AtomicU32::new(0);
    /// `yield_task_from_isr` calls.
    pub static YIELDS: AtomicU32 = AtomicU32::new(0);
}

// ----------------------------------------------------------------- tasks --

/// What a `ThreadPtr` points at.
pub struct TaskSlot {
    /// The saved machine state, swapped by the switching interrupt.
    pub context: Context,
    /// The kernel's own handle for this task.
    pub handle: TaskHandle,
    /// The stack this task owns, and the layout to free it with.
    stack: *mut u8,
    layout: Layout,
    /// `current_task_thread_semaphore`: one semaphore per thread, made on
    /// demand and owned for the life of the task.
    thread_semaphore: Option<SemaphorePtr>,
}

/// Task slots by kernel task index, so the switching interrupt can find a
/// context from whatever the scheduler chose.
static mut SLOTS: [*mut TaskSlot; MAX_TASKS] = [core::ptr::null_mut(); MAX_TASKS];

/// Record a slot against its kernel index, and answer the one it replaces.
///
/// A non-null answer is the slot of a task that deleted itself: it could not
/// free the stack it stood on, and the kernel handing its index out again is
/// what says it is gone. The caller owes it a [`release`].
#[expect(unsafe_code, reason = "one write into the slot table")]
fn register_slot(handle: TaskHandle, slot: *mut TaskSlot) -> *mut TaskSlot {
    let index = handle.index() as usize;
    // SAFETY: single core; every writer after start-up masks interrupts
    // through `with_kernel`, and `index` is below `MAX_TASKS` because the
    // kernel refuses to create more tasks than that.
    unsafe {
        match (&raw mut SLOTS).cast::<*mut TaskSlot>().add(index).as_mut() {
            Some(cell) => core::mem::replace(cell, slot),
            None => core::ptr::null_mut(),
        }
    }
}

/// Give back everything a deleted task owned: its semaphore, stack and slot.
///
/// Outside `with_kernel`, which deleting the semaphore takes for itself.
///
/// # Safety
///
/// `slot` came from `task_create`, its task is deleted and will never run
/// again, and it is no longer in the slot table.
#[expect(unsafe_code, reason = "freeing what the slot owns")]
unsafe fn release(slot: *mut TaskSlot) {
    // SAFETY: the contract: a leaked `Box` that nothing else reaches, and a
    // stack that nothing stands on.
    unsafe {
        let owned = Box::from_raw(slot);
        if let Some(semaphore) = owned.thread_semaphore {
            Semaphore::delete(semaphore);
        }
        // `main` stands on the runtime's stack, which is not ours to free.
        if !owned.stack.is_null() {
            dealloc(owned.stack, owned.layout);
        }
    }
}

/// The context of whatever task the kernel says is current.
///
/// `None` for a kernel task with no slot — the idle and timer tasks, which
/// this cell never gives stacks to because nothing ever switches to them.
#[expect(unsafe_code, reason = "one read of the slot table")]
pub fn context_of(handle: TaskHandle) -> Option<*mut Context> {
    let index = handle.index() as usize;
    // SAFETY: as `register_slot`.
    unsafe {
        let slot = *(&raw const SLOTS).cast::<*mut TaskSlot>().add(index);
        if slot.is_null() {
            None
        } else {
            Some(&raw mut (*slot).context)
        }
    }
}

/// Give `main` a slot so the scheduler can switch away from it.
///
/// Its context is zeroed and its stack is the one the runtime already gave
/// `main`; the first switch away fills the context in. It owns no heap
/// stack, so nothing here frees one.
pub fn register_main(handle: TaskHandle) {
    let slot = Box::into_raw(Box::new(TaskSlot {
        context: Context::default(),
        handle,
        stack: core::ptr::null_mut(),
        layout: Layout::new::<u8>(),
        thread_semaphore: None,
    }));
    // Start-up: the index has had no task before this one.
    let _ = register_slot(handle, slot);
}

/// Give a task the KERNEL created — `IDLE` or `Tmr Svc` — a stack and a body.
///
/// [`Kernel::start_scheduler`] creates both unconditionally, and the
/// scheduler chooses them like any other task. Without a context the
/// switching interrupt can only decline that choice after the kernel has
/// already committed it, so `current` names a task the CPU is not running —
/// which is harmless while some radio task is always ready, and the first
/// thing to break once the radio blocks every task it owns.
///
/// `body` must never return.
///
/// [`Kernel::start_scheduler`]: https://docs.rs/rusty_rtos_kernel-core
#[expect(
    unsafe_code,
    reason = "allocating a stack and building its first frame"
)]
pub fn register_kernel_task(
    handle: TaskHandle,
    body: extern "C" fn(*mut c_void),
    stack_size: usize,
) {
    let size = stack_size.max(1024);
    let layout = match Layout::from_size_align(size, 16) {
        Ok(l) => l,
        Err(_) => exhausted("a kernel task's stack (its size has no valid layout)"),
    };
    // SAFETY: a non-zero layout; the pointer is checked below.
    let stack = unsafe { alloc(layout) };
    if stack.is_null() {
        exhausted("a kernel task's stack (out of memory)");
    }
    // SAFETY: the stack is `size` bytes at `stack`; it is never freed, because
    // the kernel never deletes its own tasks.
    let context =
        unsafe { new_task_context(task_entry, body as *const () as usize, 0, stack.add(size)) };
    let slot = Box::into_raw(Box::new(TaskSlot {
        context,
        handle,
        stack,
        layout,
        thread_semaphore: None,
    }));
    // Start-up, as `register_main`.
    let _ = register_slot(handle, slot);
}

/// The handle for a task index, if this cell gave that index a context.
#[expect(unsafe_code, reason = "one read of the slot table")]
pub fn handle_for(index: u32) -> Option<TaskHandle> {
    let index = index as usize;
    if index >= MAX_TASKS {
        return None;
    }
    // SAFETY: as `register_slot`.
    unsafe {
        let slot = *(&raw const SLOTS).cast::<*mut TaskSlot>().add(index);
        if slot.is_null() {
            None
        } else {
            Some((*slot).handle)
        }
    }
}

/// The frame a radio task starts in.
///
/// The blob's entry point is `extern "C" fn(*mut c_void)` and must not
/// return; if it ever does, the task deletes itself rather than running off
/// the end of a stack that has nothing beneath it.
#[expect(
    unsafe_code,
    reason = "turning the driver's entry point back into a fn pointer"
)]
extern "C" fn task_entry(task_fn: usize, param: usize) -> ! {
    // SAFETY: `task_fn` is the pointer the radio handed `task_create`, whose
    // type the driver fixes as `extern "C" fn(*mut c_void)`.
    let entry: extern "C" fn(*mut c_void) = unsafe { core::mem::transmute(task_fn) };
    entry(param as *mut c_void);
    Scheduler.schedule_task_deletion(None);
    // `schedule_task_deletion(None)` yields and never comes back.
    loop {
        core::hint::spin_loop();
    }
}

/// The scheduler the radio runs on.
pub struct Scheduler;

#[expect(
    unsafe_code,
    reason = "the trait's priority methods are `unsafe fn`; the bodies read task slots"
)]
impl SchedulerImplementation for Scheduler {
    fn initialized(&self) -> bool {
        host().scheduler_started()
    }

    fn yield_task(&self) {
        host().yield_and_switch();
    }

    fn yield_task_from_isr(&self) {
        isr_stats::YIELDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // Already in an interrupt: ask for the switch, and it happens on the
        // way out rather than re-entering the switcher from inside itself.
        crate::port::raise_switch();
    }

    fn current_task(&self) -> ThreadPtr {
        let handle =
            with_kernel(&mut |k: &mut dyn KernelOps| Some(k.current())).unwrap_or_default();
        let index = handle.index() as usize;
        // SAFETY: as `register_slot`.
        let slot = unsafe { *(&raw const SLOTS).cast::<*mut TaskSlot>().add(index) };
        NonNull::new(slot.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    fn max_task_priority(&self) -> u32 {
        // One below the configured ceiling: the top priority belongs to the
        // timer daemon, and a radio task that outranked it would starve the
        // software timers the radio itself arms.
        u32::from(host().max_priorities()).saturating_sub(2)
    }

    fn task_create(
        &self,
        name: &str,
        task: extern "C" fn(*mut c_void),
        param: *mut c_void,
        priority: u32,
        _core_id: Option<u32>,
        task_stack_size: usize,
    ) -> ThreadPtr {
        // The stack is the adapter's to allocate -- the trait says so, and
        // it is the whole reason a stackless kernel cannot host the radio.
        let size = task_stack_size.max(2048);
        let layout = match Layout::from_size_align(size, 16) {
            Ok(l) => l,
            Err(_) => exhausted("a task stack (its size has no valid layout)"),
        };
        // SAFETY: a non-zero layout; the pointer is checked below.
        let stack = unsafe { alloc(layout) };
        if stack.is_null() {
            exhausted("a task stack (out of memory)");
        }

        let clamped = (priority as u8).min(host().max_priorities().saturating_sub(2));

        // Everything that does not need a handle is done FIRST, so that
        // creating the task and registering its slot can happen under one
        // interrupt mask.
        //
        // Order matters here and cost a board run to learn. `create_task`
        // can preempt: a new task that outranks the caller makes the kernel
        // raise the switching exception, and that exception fires the
        // instant `with_kernel` unmasks. If the slot is registered after
        // that, the exception finds no context for the task the scheduler
        // just chose, declines the swap, and leaves `current` naming a task
        // the CPU is not running — the very drift this port was fixed to
        // prevent.
        //
        // SAFETY: the stack is `size` bytes at `stack`, so one past its end
        // is `stack + size`, and it lives until `delete` frees it.
        let context = unsafe {
            new_task_context(
                task_entry,
                task as *const () as usize,
                param as usize,
                stack.add(size),
            )
        };
        let slot = Box::into_raw(Box::new(TaskSlot {
            context,
            handle: TaskHandle::NULL,
            stack,
            layout,
            thread_semaphore: None,
        }));

        let mut left_behind = core::ptr::null_mut();
        let made = with_kernel(&mut |k: &mut dyn KernelOps| {
            let handle = k.create_task(name, clamped)?;
            // SAFETY: `slot` was just leaked from a `Box` and nothing else
            // holds it yet.
            unsafe {
                (*slot).handle = handle;
            }
            left_behind = register_slot(handle, slot);
            Some(handle)
        });
        if made.is_none() {
            // SAFETY: the slot and stack are ours; no task was created.
            unsafe {
                drop(Box::from_raw(slot));
                dealloc(stack, layout);
            }
            exhausted("a task (the kernel's task arena is full)");
        }
        if !left_behind.is_null() {
            // SAFETY: this index was its task's, so that task is deleted; a
            // task that has been deleted is never resumed, and this one is
            // running. The table names the new slot.
            unsafe { release(left_behind) };
        }
        NonNull::new(slot.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    fn schedule_task_deletion(&self, task_handle: Option<ThreadPtr>) {
        let slot = match task_handle {
            Some(ptr) => ptr.as_ptr().cast::<TaskSlot>(),
            None => self.current_task().as_ptr().cast::<TaskSlot>(),
        };
        if slot.is_null() {
            return;
        }
        // SAFETY: every live `ThreadPtr` this adapter issued points at a
        // `TaskSlot` it leaked from a `Box`.
        let handle = unsafe { (*slot).handle };
        let deleting_self = with_kernel(&mut |k: &mut dyn KernelOps| {
            let me = k.current();
            let _ = k.task_delete(Some(handle));
            if me != handle {
                // Under the same mask as the deletion: once it lifts, the
                // index may belong to a new task.
                let _ = register_slot(handle, core::ptr::null_mut());
            }
            Some(me == handle)
        });
        // The kernel could not be borrowed, so the task is alive and keeps
        // what it owns.
        let Some(deleting_self) = deleting_self else {
            return;
        };

        if deleting_self {
            // The kernel has taken this task off every list; the switch
            // below never returns, so the slot and its stack are left for
            // the next `task_create` that gets the index, which releases
            // them. Freeing the stack we are standing on is the one thing
            // that must not happen here.
            host().yield_and_switch();
            return;
        }
        // SAFETY: the task is deleted and not running, and out of the table.
        unsafe { release(slot) };
    }

    fn current_task_thread_semaphore(&self) -> SemaphorePtr {
        let slot = self.current_task().as_ptr().cast::<TaskSlot>();
        if slot.is_null() {
            exhausted("a thread semaphore (asked for by a task this adapter did not create)");
        }
        // SAFETY: as `schedule_task_deletion`.
        unsafe {
            if let Some(existing) = (*slot).thread_semaphore {
                return existing;
            }
            let made = Semaphore::create(SemaphoreKind::Counting { max: 1, initial: 0 });
            (*slot).thread_semaphore = Some(made);
            made
        }
    }

    unsafe fn task_priority(&self, task: ThreadPtr) -> u32 {
        let slot = task.as_ptr().cast::<TaskSlot>();
        // SAFETY: the caller guarantees the pointer came from `task_create`.
        let handle = unsafe { (*slot).handle };
        with_kernel(&mut |k: &mut dyn KernelOps| k.task_priority_get(Some(handle)).map(u32::from))
            .unwrap_or(0)
    }

    unsafe fn set_task_priority(&self, task: ThreadPtr, priority: u32) {
        let slot = task.as_ptr().cast::<TaskSlot>();
        // SAFETY: as `task_priority`.
        let handle = unsafe { (*slot).handle };
        let clamped = (priority as u8).min(host().max_priorities().saturating_sub(2));
        with_kernel(&mut |k: &mut dyn KernelOps| {
            let _ = k.set_priority(Some(handle), clamped);
            Some(())
        });
    }

    fn usleep(&self, us: u32) {
        let ticks = ticks_from_us(u64::from(us));
        with_kernel(&mut |k: &mut dyn KernelOps| {
            let _ = k.delay(ticks);
            Some(())
        });
        host().yield_and_switch();
    }

    fn usleep_until(&self, target: u64) {
        let now = host().now_us();
        if target > now {
            self.usleep(target.saturating_sub(now).min(u64::from(u32::MAX)) as u32);
        }
    }

    fn now(&self) -> u64 {
        host().now_us()
    }
}

// ------------------------------------------------------------ semaphores --

/// A semaphore the radio owns.
struct Sem {
    handle: QueueHandle,
}

/// The radio's semaphores and mutexes, each one a kernel semaphore.
pub struct Semaphore;

#[expect(
    unsafe_code,
    reason = "the trait's methods are `unsafe fn` over a handle the driver owns"
)]
impl SemaphoreImplementation for Semaphore {
    fn create(kind: SemaphoreKind) -> SemaphorePtr {
        let handle = with_kernel(&mut |k: &mut dyn KernelOps| match kind {
            SemaphoreKind::Counting { max, initial } => {
                k.semaphore_create_counting(max as usize, initial as usize)
            }
            SemaphoreKind::Mutex => k.mutex_create(),
            SemaphoreKind::RecursiveMutex => k.mutex_create_recursive(),
        });
        let Some(handle) = handle else {
            exhausted("a semaphore (the kernel's queue arena is full)");
        };
        let boxed = Box::into_raw(Box::new(Sem { handle }));
        NonNull::new(boxed.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    unsafe fn delete(semaphore: SemaphorePtr) {
        // SAFETY: the caller guarantees this came from `create`.
        let owned = unsafe { Box::from_raw(semaphore.as_ptr().cast::<Sem>()) };
        with_kernel(&mut |k: &mut dyn KernelOps| {
            let _ = k.queue_delete(owned.handle);
            Some(())
        });
    }

    unsafe fn take(semaphore: SemaphorePtr, timeout_us: Option<u32>) -> bool {
        let ticks = timeout_us.map_or(u64::MAX, |us| ticks_from_us(u64::from(us)));
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        block_on(move |k: &mut dyn KernelOps| k.semaphore_take(handle, ticks))
    }

    unsafe fn take_with_deadline(semaphore: SemaphorePtr, deadline_instant: Option<u64>) -> bool {
        let ticks = ticks_until(deadline_instant);
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        block_on(move |k: &mut dyn KernelOps| k.semaphore_take(handle, ticks))
    }

    unsafe fn give(semaphore: SemaphorePtr) -> bool {
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        block_on(move |k: &mut dyn KernelOps| k.semaphore_give(handle))
    }

    unsafe fn try_give_from_isr(
        semaphore: SemaphorePtr,
        higher_prio_task_waken: Option<&mut bool>,
    ) -> bool {
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        let woken = with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_give_from_isr(handle));
        isr_stats::SEM_GIVES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if woken.is_none() {
            isr_stats::SEM_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        match woken {
            Some(w) => {
                if let Some(flag) = higher_prio_task_waken {
                    *flag = w;
                }
                true
            }
            None => false,
        }
    }

    unsafe fn current_count(semaphore: SemaphorePtr) -> u32 {
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_count(handle).map(|c| c as u32))
            .unwrap_or(0)
    }

    unsafe fn try_take(semaphore: SemaphorePtr) -> bool {
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        // Zero ticks: the kernel answers `Ready` or fails, never `Blocked`.
        matches!(
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_take(handle, 0)),
            Some(Blocked::Completed)
        )
    }

    unsafe fn try_take_from_isr(
        semaphore: SemaphorePtr,
        _higher_prio_task_waken: Option<&mut bool>,
    ) -> bool {
        // SAFETY: as `delete`.
        let handle = unsafe { (*semaphore.as_ptr().cast::<Sem>()).handle };
        matches!(
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_take(handle, 0)),
            Some(Blocked::Completed)
        )
    }
}

// ---------------------------------------------------------------- queues --

/// A bounded buffer with the payload in a heap ring and the blocking in two
/// counting semaphores. See the module docs for why it cannot simply be one
/// of the kernel's queues.
///
/// # The ring is guarded by the INTERRUPT MASK, not by a mutex
///
/// The radio sends to some of these queues from its interrupt handler. The
/// first version guarded the ring with a kernel mutex, which a task takes and
/// an interrupt cannot -- so an interrupt `push` could land between a task's
/// read of `tail` and its write, and two events shared one slot. Every ring
/// mutation now happens under [`Critical`], the same mask the interrupt runs
/// behind, so there is no window.
///
/// The two semaphores carry the blocking, and both sides keep them exact:
/// `filled` counts items a receiver may take, `empty` counts slots a sender
/// may fill. The interrupt send used to skip `empty`, so the count of free
/// slots drifted upward with every interrupt-side event.
struct Q {
    storage: *mut u8,
    layout: Layout,
    capacity: usize,
    item_size: usize,
    /// Counts items present; a receiver takes it.
    filled: QueueHandle,
    /// Counts free slots; a sender takes it.
    empty: QueueHandle,
    head: usize,
    tail: usize,
    len: usize,
}

/// The radio's queues: a heap ring guarded by the mask, blocking on two
/// kernel semaphores.
pub struct Queue;

impl Queue {
    /// Copy one item into the ring at the front or the back.
    ///
    /// # Safety
    /// `q` must be live, `item` must point at `item_size` readable bytes, and
    /// the caller must have reserved a slot (taken `empty`).
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "`capacity >= 1`, `head`/`tail` stay below it, `len < capacity` because a slot was reserved, and `index * item_size` is below the `checked_mul` product `create` sized the ring with"
    )]
    #[expect(unsafe_code, reason = "a byte copy into the ring")]
    unsafe fn push(q: *mut Q, item: *const u8, front: bool) {
        let _mask = Critical::enter();
        // SAFETY: the caller's contract; the mask excludes every other writer.
        unsafe {
            let cap = (*q).capacity;
            let size = (*q).item_size;
            let index = if front {
                (*q).head = ((*q).head + cap - 1) % cap;
                (*q).head
            } else {
                let at = (*q).tail;
                (*q).tail = (at + 1) % cap;
                at
            };
            core::ptr::copy_nonoverlapping(item, (*q).storage.add(index * size), size);
            (*q).len += 1;
        }
    }

    /// Copy one item out of the ring, or drop it when `item` is null.
    ///
    /// # Safety
    /// As [`Queue::push`], with `item` null or writable for `item_size`, and
    /// the caller must have claimed an item (taken `filled`).
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "`capacity >= 1`, `head` stays below it, `len >= 1` because an item was claimed, and `at * item_size` is below the `checked_mul` product `create` sized the ring with"
    )]
    #[expect(unsafe_code, reason = "a byte copy out of the ring")]
    unsafe fn pop(q: *mut Q, item: *mut u8) {
        let _mask = Critical::enter();
        // SAFETY: as `push`.
        unsafe {
            let cap = (*q).capacity;
            let size = (*q).item_size;
            let at = (*q).head;
            (*q).head = (at + 1) % cap;
            if !item.is_null() {
                core::ptr::copy_nonoverlapping((*q).storage.add(at * size), item, size);
            }
            (*q).len -= 1;
        }
    }
}

#[expect(
    unsafe_code,
    reason = "the trait's methods are `unsafe fn` over a pointer the driver owns"
)]
impl QueueImplementation for Queue {
    fn create(capacity: usize, item_size: usize) -> QueuePtr {
        // A zero-capacity queue would be a zero-sized ring that every send
        // overflows; the radio never asks for one, but the trait permits it.
        let capacity = capacity.max(1);
        let Some(bytes) = capacity.checked_mul(item_size) else {
            exhausted("a queue (capacity x item size overflows)");
        };
        let Ok(layout) = Layout::from_size_align(bytes.max(1), 8) else {
            exhausted("a queue (its size has no valid layout)");
        };
        // SAFETY: a non-zero layout; the pointer is checked below.
        let storage = unsafe { alloc(layout) };
        if storage.is_null() {
            exhausted("a queue (out of memory)");
        }
        let made = with_kernel(&mut |k: &mut dyn KernelOps| {
            let filled = k.semaphore_create_counting(capacity, 0)?;
            let empty = k.semaphore_create_counting(capacity, capacity)?;
            Some((filled, empty))
        });
        let Some((filled, empty)) = made else {
            // SAFETY: the storage is ours and nothing else holds it.
            unsafe { dealloc(storage, layout) };
            exhausted("a queue (the kernel's queue arena is full)");
        };
        let boxed = Box::into_raw(Box::new(Q {
            storage,
            layout,
            capacity,
            item_size,
            filled,
            empty,
            head: 0,
            tail: 0,
            len: 0,
        }));
        NonNull::new(boxed.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    unsafe fn delete(queue: QueuePtr) {
        // SAFETY: a live pointer from `create`, never used again.
        let owned = unsafe { Box::from_raw(queue.as_ptr().cast::<Q>()) };
        with_kernel(&mut |k: &mut dyn KernelOps| {
            let _ = k.queue_delete(owned.filled);
            let _ = k.queue_delete(owned.empty);
            Some(())
        });
        // SAFETY: allocated in `create` with this layout.
        unsafe { dealloc(owned.storage, owned.layout) };
    }

    unsafe fn send_to_front(queue: QueuePtr, item: *const u8, timeout_us: Option<u32>) -> bool {
        let ticks = timeout_us.map_or(u64::MAX, |us| ticks_from_us(u64::from(us)));
        // SAFETY: the caller's contract.
        unsafe { send(queue, item, ticks, true) }
    }

    unsafe fn send_to_front_with_deadline(
        queue: QueuePtr,
        item: *const u8,
        deadline_instant: Option<u64>,
    ) -> bool {
        // SAFETY: the caller's contract.
        unsafe { send(queue, item, ticks_until(deadline_instant), true) }
    }

    unsafe fn send_to_back(queue: QueuePtr, item: *const u8, timeout_us: Option<u32>) -> bool {
        let ticks = timeout_us.map_or(u64::MAX, |us| ticks_from_us(u64::from(us)));
        // SAFETY: the caller's contract.
        unsafe { send(queue, item, ticks, false) }
    }

    unsafe fn send_to_back_with_deadline(
        queue: QueuePtr,
        item: *const u8,
        deadline_instant: Option<u64>,
    ) -> bool {
        // SAFETY: the caller's contract.
        unsafe { send(queue, item, ticks_until(deadline_instant), false) }
    }

    unsafe fn try_send_to_back_from_isr(
        queue: QueuePtr,
        item: *const u8,
        higher_prio_task_waken: Option<&mut bool>,
    ) -> bool {
        let q = queue.as_ptr().cast::<Q>();
        isr_stats::QUEUE_SENDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // SAFETY: the caller's contract.
        let (empty, filled) = unsafe { ((*q).empty, (*q).filled) };
        // From an interrupt nothing may block: reserve a slot or refuse.
        let reserved = matches!(
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_take(empty, 0)),
            Some(Blocked::Completed)
        );
        if !reserved {
            isr_stats::QUEUE_FULL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return false;
        }
        // SAFETY: a slot is reserved.
        unsafe { Queue::push(q, item, false) };
        let woken = with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_give_from_isr(filled));
        if let (Some(w), Some(flag)) = (woken, higher_prio_task_waken) {
            *flag = w;
        }
        true
    }

    unsafe fn receive(queue: QueuePtr, item: *mut u8, timeout_us: Option<u32>) -> bool {
        let ticks = timeout_us.map_or(u64::MAX, |us| ticks_from_us(u64::from(us)));
        // SAFETY: the caller's contract.
        unsafe { receive_inner(queue, item, ticks) }
    }

    unsafe fn receive_with_deadline(
        queue: QueuePtr,
        item: *mut u8,
        deadline_instant: Option<u64>,
    ) -> bool {
        // SAFETY: the caller's contract.
        unsafe { receive_inner(queue, item, ticks_until(deadline_instant)) }
    }

    unsafe fn try_receive_from_isr(
        queue: QueuePtr,
        item: *mut u8,
        higher_prio_task_waken: Option<&mut bool>,
    ) -> bool {
        let q = queue.as_ptr().cast::<Q>();
        // SAFETY: the caller's contract.
        let (empty, filled) = unsafe { ((*q).empty, (*q).filled) };
        let claimed = matches!(
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_take(filled, 0)),
            Some(Blocked::Completed)
        );
        if !claimed {
            return false;
        }
        // SAFETY: an item is claimed.
        unsafe { Queue::pop(q, item) };
        let woken = with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_give_from_isr(empty));
        if let (Some(w), Some(flag)) = (woken, higher_prio_task_waken) {
            *flag = w;
        }
        true
    }

    unsafe fn remove(queue: QueuePtr, _item: *const u8) {
        // `remove` drops the item at the head. The driver uses it to discard
        // a message it has already peeked, which is the only shape this
        // adapter can honour without scanning by value -- an item is
        // `item_size` opaque bytes and nothing here may interpret them.
        let q = queue.as_ptr().cast::<Q>();
        // SAFETY: the caller's contract.
        let (empty, filled) = unsafe { ((*q).empty, (*q).filled) };
        let claimed = matches!(
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_take(filled, 0)),
            Some(Blocked::Completed)
        );
        if claimed {
            // SAFETY: an item is claimed; a null destination drops it.
            unsafe { Queue::pop(q, core::ptr::null_mut()) };
            block_on(move |k: &mut dyn KernelOps| k.semaphore_give(empty));
        }
    }

    fn messages_waiting(queue: QueuePtr) -> usize {
        let q = queue.as_ptr().cast::<Q>();
        let _mask = Critical::enter();
        // SAFETY: a live pointer from `create`, read under the mask.
        unsafe { (*q).len }
    }
}

/// A blocking send.
///
/// # Safety
/// `queue` live, `item` readable for the queue's item size.
#[expect(unsafe_code, reason = "reads the queue the caller vouches for")]
unsafe fn send(queue: QueuePtr, item: *const u8, ticks: u64, front: bool) -> bool {
    let q = queue.as_ptr().cast::<Q>();
    // SAFETY: the caller's contract.
    let (empty, filled) = unsafe { ((*q).empty, (*q).filled) };
    if !block_on(move |k: &mut dyn KernelOps| k.semaphore_take(empty, ticks)) {
        return false;
    }
    // SAFETY: a slot is reserved.
    unsafe { Queue::push(q, item, front) };
    block_on(move |k: &mut dyn KernelOps| k.semaphore_give(filled));
    true
}

/// A blocking receive.
///
/// # Safety
/// `queue` live, `item` writable for the queue's item size.
#[expect(unsafe_code, reason = "reads the queue the caller vouches for")]
unsafe fn receive_inner(queue: QueuePtr, item: *mut u8, ticks: u64) -> bool {
    let q = queue.as_ptr().cast::<Q>();
    // SAFETY: the caller's contract.
    let (empty, filled) = unsafe { ((*q).empty, (*q).filled) };
    if !block_on(move |k: &mut dyn KernelOps| k.semaphore_take(filled, ticks)) {
        return false;
    }
    // SAFETY: an item is claimed.
    unsafe { Queue::pop(q, item) };
    block_on(move |k: &mut dyn KernelOps| k.semaphore_give(empty));
    true
}

// ----------------------------------------------------------- wait queues --

/// A wait queue: everyone waiting is released by one `notify`.
///
/// Built from a counting semaphore plus the number of waiters, because
/// "wake all" is not something a semaphore does on its own.
struct WQ {
    sem: QueueHandle,
    waiters: usize,
}

/// The radio's wait queues: a counting semaphore plus a waiter count.
pub struct WaitQueue;

#[expect(
    unsafe_code,
    reason = "the trait's methods are `unsafe fn` over a pointer the driver owns"
)]
impl WaitQueueImplementation for WaitQueue {
    fn create() -> WaitQueuePtr {
        let Some(sem) =
            with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_create_counting(64, 0))
        else {
            exhausted("a wait queue (the kernel's queue arena is full)");
        };
        let boxed = Box::into_raw(Box::new(WQ { sem, waiters: 0 }));
        NonNull::new(boxed.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    unsafe fn delete(queue: WaitQueuePtr) {
        // SAFETY: the caller guarantees this came from `create`.
        let owned = unsafe { Box::from_raw(queue.as_ptr().cast::<WQ>()) };
        with_kernel(&mut |k: &mut dyn KernelOps| {
            let _ = k.queue_delete(owned.sem);
            Some(())
        });
    }

    unsafe fn wait_until(queue: WaitQueuePtr, deadline_instant: Option<u64>) {
        let wq = queue.as_ptr().cast::<WQ>();
        // Under the mask: `waiters` is a read-modify-write, and a tick can
        // preempt one waiting task between its load and its store while
        // another task registers -- one registration lost, one waiter never
        // released by `notify`.
        let sem = {
            let _mask = Critical::enter();
            // SAFETY: a live pointer from `create`.
            unsafe {
                (*wq).waiters = (*wq).waiters.saturating_add(1);
                (*wq).sem
            }
        };
        let ticks = ticks_until(deadline_instant);
        block_on(move |k: &mut dyn KernelOps| k.semaphore_take(sem, ticks));
        let _mask = Critical::enter();
        // SAFETY: as above.
        unsafe {
            (*wq).waiters = (*wq).waiters.saturating_sub(1);
        }
    }

    unsafe fn notify(queue: WaitQueuePtr) {
        let wq = queue.as_ptr().cast::<WQ>();
        // SAFETY: a live pointer from `create`.
        let (sem, waiters) = unsafe { ((*wq).sem, (*wq).waiters) };
        // Release every current waiter: this is a condition variable's
        // broadcast, not a semaphore's signal.
        for _ in 0..waiters {
            block_on(move |k: &mut dyn KernelOps| k.semaphore_give(sem));
        }
    }

    unsafe fn notify_from_isr(queue: WaitQueuePtr, higher_prio_task_waken: Option<&mut bool>) {
        let wq = queue.as_ptr().cast::<WQ>();
        // SAFETY: a live pointer from `create`.
        let (sem, waiters) = unsafe { ((*wq).sem, (*wq).waiters) };
        let mut any = false;
        for _ in 0..waiters {
            if let Some(w) =
                with_kernel(&mut |k: &mut dyn KernelOps| k.semaphore_give_from_isr(sem))
            {
                any |= w;
            }
        }
        if let Some(flag) = higher_prio_task_waken {
            *flag = any;
        }
    }
}

// ---------------------------------------------------------------- timers --

/// A radio timer.
///
/// NOT one of the kernel's software timers: those dispatch by a `u16`
/// callback index through the timer daemon, which cannot carry a C function
/// pointer handed over at runtime. The radio's timers live in the cell's own
/// table and are serviced by a task built on nothing but `delay` and a
/// microsecond clock.
struct T {
    index: usize,
}

/// The radio's timers, held in this crate's table and fired by
/// [`service_timers`](crate::service_timers).
pub struct Timer;

#[expect(
    unsafe_code,
    reason = "the trait's methods are `unsafe fn` over a pointer the driver owns"
)]
impl TimerImplementation for Timer {
    fn create(function: unsafe extern "C" fn(*mut c_void), data: *mut c_void) -> TimerPtr {
        let index = crate::timers::remember(function, data);
        if index == usize::MAX {
            exhausted("a radio timer (the timer table is full)");
        }
        let boxed = Box::into_raw(Box::new(T { index }));
        NonNull::new(boxed.cast::<()>()).unwrap_or(NonNull::dangling())
    }

    unsafe fn delete(timer: TimerPtr) {
        // SAFETY: the caller guarantees this came from `create`.
        let owned = unsafe { Box::from_raw(timer.as_ptr().cast::<T>()) };
        crate::timers::forget(owned.index);
    }

    unsafe fn arm(timer: TimerPtr, timeout: u64, periodic: bool) {
        // SAFETY: a live pointer from `create`.
        let index = unsafe { (*timer.as_ptr().cast::<T>()).index };
        crate::timers::arm(index, timeout, periodic);
    }

    unsafe fn is_active(timer: TimerPtr) -> bool {
        // SAFETY: a live pointer from `create`.
        let index = unsafe { (*timer.as_ptr().cast::<T>()).index };
        crate::timers::active(index)
    }

    unsafe fn disarm(timer: TimerPtr) {
        // SAFETY: a live pointer from `create`.
        let index = unsafe { (*timer.as_ptr().cast::<T>()).index };
        crate::timers::disarm(index);
    }
}
