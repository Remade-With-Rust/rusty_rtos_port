//! The radio adapter's task bookkeeping, on RV32 and without a radio.
//!
//! `esp-radio-rtos-driver` builds only for a chip, so the adapter cannot have a
//! host test. This is the same thing on QEMU `virt`: the adapter's own code over
//! a kernel that is a table of slots, and an allocator that counts.
//!
//! It checks what a driver that starts and stops its tasks for ever relies on:
//! a fresh task can be resumed by the trap the adapter's switch takes, deleting
//! one gives everything back, and the slot table never loses a live task.

#![no_std]
#![no_main]

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use esp_radio_rtos_driver::{SchedulerImplementation as _, ThreadPtr};
use panic_halt as _;
use riscv as _; // the critical section semihosting prints under
use riscv_rt::entry;
use riscv_semihosting::{debug, hprintln};
use rusty_rtos_core::handle::{QueueHandle, TaskHandle};
use rusty_rtos_port_esp_radio::{context_of, install, Blocked, KernelOps, RadioHost, Scheduler};

// ---- a counting allocator: four size classes, each with a free list ---------

struct Heap(UnsafeCell<([usize; 4], usize)>);
static LIVE: AtomicUsize = AtomicUsize::new(0);
const CLASSES: [usize; 4] = [64, 512, 4096, 16384];
static mut ARENA: [u128; 65536] = [0; 65536];
// SAFETY: one hart and no handler allocates.
unsafe impl Sync for Heap {}
fn class(l: &Layout) -> usize {
    let n = l.size().max(l.align());
    CLASSES.iter().position(|c| *c >= n).unwrap_or(4)
}
// SAFETY: blocks are disjoint, 16-aligned and at least as large as asked for.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let k = class(&l);
        if k == 4 {
            return core::ptr::null_mut();
        }
        let (free, top) = &mut *self.0.get();
        LIVE.fetch_add(l.size(), Relaxed);
        if free[k] != 0 {
            let p = free[k] as *mut usize;
            free[k] = p.read();
            return p.cast();
        }
        let p = (&raw mut ARENA).cast::<u8>().add(*top);
        *top += CLASSES[k];
        if *top > 65536 * 16 {
            return core::ptr::null_mut();
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let (free, _) = &mut *self.0.get();
        LIVE.fetch_sub(l.size(), Relaxed);
        p.cast::<usize>().write(free[class(&l)]);
        free[class(&l)] = p as usize;
    }
}
#[global_allocator]
static HEAP: Heap = Heap(UnsafeCell::new(([0; 4], 0)));

// ---- a kernel that is only its tables ---------------------------------------

const TASKS: usize = 4;
struct Tables {
    /// Occupied, and how often the index has been used.
    tasks: [(bool, u32); TASKS],
    current: usize,
    queues: u32,
}
struct Kernel(UnsafeCell<Tables>);
// SAFETY: one hart; `with_kernel` is never re-entered.
unsafe impl Sync for Kernel {}
static KERNEL: Kernel = Kernel(UnsafeCell::new(Tables {
    tasks: [(false, 0); TASKS],
    current: 0,
    queues: 0,
}));
fn tables() -> &'static mut Tables {
    // SAFETY: every use ends before the next begins.
    unsafe { &mut *KERNEL.0.get() }
}
impl KernelOps for Tables {
    fn current(&mut self) -> TaskHandle {
        TaskHandle::from_parts(self.current as u32, self.tasks[self.current].1)
    }
    fn create_task(&mut self, _: &str, _: u8) -> Option<TaskHandle> {
        let i = self.tasks.iter().position(|t| !t.0)?;
        self.tasks[i] = (true, self.tasks[i].1 + 1);
        Some(TaskHandle::from_parts(i as u32, self.tasks[i].1))
    }
    fn task_delete(&mut self, task: Option<TaskHandle>) -> Option<()> {
        let i = task.map_or(self.current, |t| t.index() as usize);
        self.tasks[i].0 = false;
        Some(())
    }
    fn task_priority_get(&mut self, _: Option<TaskHandle>) -> Option<u8> {
        Some(1)
    }
    fn set_priority(&mut self, _: Option<TaskHandle>, _: u8) -> Option<()> {
        Some(())
    }
    fn delay(&mut self, _: u64) -> Option<()> {
        Some(())
    }
    fn semaphore_create_counting(&mut self, _: usize, _: usize) -> Option<QueueHandle> {
        self.queues += 1;
        Some(QueueHandle::from_parts(self.queues, 1))
    }
    fn semaphore_take(&mut self, _: QueueHandle, _: u64) -> Option<Blocked> {
        Some(Blocked::Completed)
    }
    fn semaphore_give(&mut self, _: QueueHandle) -> Option<Blocked> {
        Some(Blocked::Completed)
    }
    fn semaphore_give_from_isr(&mut self, _: QueueHandle) -> Option<bool> {
        Some(false)
    }
    fn semaphore_count(&mut self, _: QueueHandle) -> Option<usize> {
        Some(0)
    }
    fn mutex_create(&mut self) -> Option<QueueHandle> {
        self.semaphore_create_counting(1, 1)
    }
    fn mutex_create_recursive(&mut self) -> Option<QueueHandle> {
        self.semaphore_create_counting(1, 1)
    }
    fn queue_delete(&mut self, _: QueueHandle) -> Option<()> {
        self.queues -= 1;
        Some(())
    }
}

/// Set: another task runs, and creates one, the moment the next `with_kernel`
/// unmasks.
static PREEMPT: AtomicBool = AtomicBool::new(false);
/// Set: the kernel is already borrowed, so `with_kernel` may not call back.
static BORROWED: AtomicBool = AtomicBool::new(false);

struct Host;
impl RadioHost for Host {
    fn max_tasks(&self) -> usize {
        TASKS
    }
    fn max_priorities(&self) -> u8 {
        8
    }
    fn scheduler_started(&self) -> bool {
        true
    }
    fn enter_critical(&self) -> u32 {
        0
    }
    fn exit_critical(&self, _: u32) {}
    fn tick_hz(&self) -> u32 {
        1000
    }
    fn now_us(&self) -> u64 {
        0
    }
    fn yield_and_switch(&self) {}
    fn with_kernel(&self, f: &mut dyn FnMut(&mut dyn KernelOps)) {
        if BORROWED.load(Relaxed) {
            return;
        }
        f(tables());
        if PREEMPT.swap(false, Relaxed) {
            create();
        }
    }
}

extern "C" fn body(_: *mut c_void) {}
fn create() -> ThreadPtr {
    Scheduler.task_create("radio", body, core::ptr::null_mut(), 1, None, 4096)
}
fn live() -> (usize, u32) {
    (LIVE.load(Relaxed), tables().queues)
}

#[entry]
fn main() -> ! {
    hprintln!("=== the radio adapter's tasks, over a table for a kernel (QEMU virt) ===");
    install(&Host);
    let mut failed = false;
    let mut check = |ok: bool, what: &str, a: usize, b: usize| {
        failed |= !ok;
        hprintln!("{} {} {} {}", if ok { "ok  " } else { "FAIL" }, what, a, b);
    };

    // The adapter's switch is a machine software interrupt, so a task is first
    // entered by `mret`: the frame needs a pc and a status.
    let first = create();
    // SAFETY: the task just created has a slot.
    let (pc, status) = unsafe {
        let c = &*context_of(TaskHandle::from_parts(0, 1)).unwrap();
        (c.mepc, c.mstatus)
    };
    check(pc != 0 && status & 0x1880 == 0x1880, "a fresh frame can be resumed by mret: mepc mstatus", pc, status);

    // Another task's deletion, with a semaphore it asked for.
    let base = live();
    for _ in 0..20 {
        let t = create();
        tables().current = 1;
        let _ = Scheduler.current_task_thread_semaphore();
        tables().current = 0;
        Scheduler.schedule_task_deletion(Some(t));
    }
    let now = live();
    check(now.0 == base.0, "deleting another: bytes before, after", base.0, now.0);
    check(now.1 == base.1, "deleting another: semaphores before, after", base.1 as usize, now.1 as usize);

    // A task that deletes itself leaves its stack, which it stands on, until
    // its index is used again. So one may be outstanding, not twenty.
    let one = {
        let t = create();
        let one = live().0 - base.0;
        Scheduler.schedule_task_deletion(Some(t));
        one
    };
    for _ in 0..20 {
        create();
        tables().current = 1;
        let _ = Scheduler.current_task_thread_semaphore();
        Scheduler.schedule_task_deletion(None);
        tables().current = 0;
    }
    let now = live();
    check(now.0 <= base.0 + one + 64, "deleting oneself: bytes before, after", base.0, now.0);
    check(now.1 <= base.1 + 1, "deleting oneself: semaphores before, after", base.1 as usize, now.1 as usize);

    // Preempted as the kernel lets go: the new task gets the index just freed,
    // and must keep its context.
    let t = create();
    PREEMPT.store(true, Relaxed);
    Scheduler.schedule_task_deletion(Some(t));
    let kept = context_of(TaskHandle::from_parts(1, 0)).is_some();
    check(tables().tasks[1].0 && kept, "a task created during a deletion has a context", usize::from(kept), 1);

    // A kernel that cannot be borrowed deletes nothing, so nothing is freed.
    let before = live();
    BORROWED.store(true, Relaxed);
    Scheduler.schedule_task_deletion(Some(first));
    BORROWED.store(false, Relaxed);
    let after = live();
    check(before == after, "a refused deletion frees nothing: bytes", before.0, after.0);

    if failed {
        hprintln!("RESULT: FAIL -- the adapter loses tasks or what they own");
        debug::exit(debug::EXIT_FAILURE);
    } else {
        hprintln!("RESULT: PASS -- every task given back what it took");
        debug::exit(debug::EXIT_SUCCESS);
    }
    loop {}
}
