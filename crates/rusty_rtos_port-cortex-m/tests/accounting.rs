//! What the port counts, on the host, where the registers are stubs.

use rusty_rtos_core::isr::Woken;
use rusty_rtos_core::port::Port;
use rusty_rtos_port_cortex_m::CortexMPort;

/// `Kernel::port_yield` calls `count_yield` and then `yield_now`, so a port
/// that counts in both reports twice the yields the kernel made. The RISC-V and
/// Xtensa ports have always counted once.
#[test]
fn a_kernel_yield_is_counted_once() {
    let port = CortexMPort::new();
    port.count_yield();
    port.yield_now();
    assert_eq!(port.yield_count(), 1, "one `portYIELD()`, one count");

    // Nobody counts for a handler, so this one the port counts itself.
    port.yield_from_isr(Woken::NO);
    assert_eq!(port.yield_count(), 1, "nothing woken, no yield");
    port.yield_from_isr(Woken::YES);
    assert_eq!(port.yield_count(), 2);
}
