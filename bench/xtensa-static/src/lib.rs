//! One function a row, each the port call a kernel or a handler makes. The
//! count is every instruction in the body, all arms, `entry` and `retw`
//! included: a static size of the path, not an execution.
#![no_std]
use core::hint::black_box;
use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;
use rusty_rtos_port_xtensa::{new_task_context, Context, XtensaPort};

#[no_mangle]
pub fn row_enter(p: &XtensaPort) {
    p.enter_critical();
}
#[no_mangle]
pub fn row_exit(p: &XtensaPort) {
    p.exit_critical();
}
#[no_mangle]
pub fn row_section(p: &XtensaPort, w: &mut [u32; 4]) {
    p.enter_critical();
    w[1] = w[1].wrapping_add(w[0]);
    p.exit_critical();
    p.enter_critical();
    w[3] ^= w[1];
    p.exit_critical();
}
#[no_mangle]
pub fn row_isr_mask(p: &XtensaPort, w: &mut [u32; 4]) {
    let m = p.enter_critical_from_isr();
    w[1] = w[1].wrapping_add(w[0]);
    p.exit_critical_from_isr(m);
}
#[no_mangle]
pub fn row_tick(p: &XtensaPort) {
    p.count_tick();
}
#[no_mangle]
pub fn row_yield(p: &XtensaPort) {
    p.count_yield();
    p.yield_now();
}
#[no_mangle]
pub fn row_yield_from_isr(p: &XtensaPort, w: Woken) {
    p.yield_from_isr(w);
}
#[no_mangle]
pub fn row_in_isr(p: &XtensaPort) -> bool {
    p.in_isr()
}
extern "C" fn wrapper(_: usize, _: usize) {
    black_box(());
}
/// # Safety
/// `top` is one past a writable stack.
#[no_mangle]
pub unsafe fn row_new_ctx(out: &mut Context, f: usize, a: usize, top: *mut u8) {
    // SAFETY: the caller's.
    *out = unsafe { new_task_context(wrapper, f, a, top) };
}
