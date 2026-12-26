# rusty_rtos_port — the ledger

Every number this package claims, with the run that produced it. A row
without a method is not a number. Counters before clocks; an external oracle
before a self-metric; the method line names the machine, the pinning, the arm
order and the null-arm floor for anything timed.

## After the review of the five veins (2026-12-25)

An independent review of the entry below asked five questions. Three were
defects, each now with a check that failed first. **No row moved**: rv32, M3,
M4F and Xtensa read what the table below says, every anchor too.

| fix | the check | before | after | cost |
|---|---|---:|---:|---|
| Cortex-M tickless stops SysTick, then reads COUNTFLAG | `mps2-an385-qemu-tickphase`: windows lost to a wake at their last cycles | 5 of 1,000 | 0 | none: two register accesses changed places. The sleep has no row |
| `pend_switch` and `init_stack` are compiler barriers | `mps2-an385-qemu-switch`: plain writes before a yield that the switch does not see | 20 of 20 | 0 | none, once `#[inline]` is said (below) |
| RISC-V `switch_context(Some(null), _)` discards again | `riscv32-qemu-switch`: a task that leaves with null | hangs | discarded | none where the compiler knows the pointer is not null, which is every caller here; one branch a switch where it does not |
| the Xtensa from-ISR test runs the pair against a model of `PS` | an enter, and an exit, that do nothing | passed | both fail | test only |

**Corrected.** The null test was dropped by `d1af21e`, and its -2.3% on
`switch_coop` did not depend on that: it comes from choosing the entry in Rust.
The review called the missing barrier possible and not observed; it is
observable, in an LTO build, and `pend_switch` had lacked it since before the
veins. `ce6ac50` only widened it to the first frame.

**A fence is not free by itself.** `compiler_fence` emits nothing, but it is a
call to the pass that decides what may be inlined from another crate. With it
and without `#[inline]`, `pend_switch`, `tick` and `yield_from_isr` went out of
line: M3 `switch` 176,026 -> 204,020, `switch_self` 88,014 -> 102,011,
`switch_fresh` 234,020 -> 254,019, `tick_count` 26,192 -> 52,030, `isr_query`
28,017 -> 32,013; M4F moved by the same amounts. The entry below
calls `#[inline]` on `pend_switch` refuted at 0; it is load bearing now.

**The same on RISC-V, fixed after (2026-12-26).** `raise_switch` was the same bare
volatile write. `firmware/riscv32-qemu-preempt` now makes twenty requests between
two plain writes: 20 of 20 were not seen by the interrupt, and with a
`compiler_fence` on each side 0 are. Cost: none, all 19 rv32 rows and anchors are
identical; `raise_switch` already said `#[inline]`.

**Not known.** The tickless check aims a second timer at one or two
instructions, so its 5 in 1,000 belongs to this build and this emulator, not to
a device. The barrier check needs LTO to fail.

Method: as below, same rigs, same rustc 1.100.1. Gate: 44 tests pass, 2
ignored; clippy, fmt and the unsafe census clean; five Cortex-M and four RV32
cells pass. The Cortex-M `preempt` and `tickless` cells, here and in the entry
below, were built with `rusty_rtos_core` patched to the sibling checkout in a
git-ignored `.cargo/config.toml`; without it they do not compile
(`firmware/README.md`).

## Five veins of instructions, and the bugs beside them (2026-12-25)

Whole rows, `d06969c` (the bench, nothing optimised) against the end of the
branch, fixes included. Every anchor is unmoved. A row is the whole loop, the
bench's own instructions included, so it is not the cost of one operation.

| row | before | after | |
|---|---:|---:|---:|
| rv32 `crit_on` / `crit_off` | 68,040 / 64,040 | 62,040 / 62,040 | -8.8% / -3.1% |
| rv32 `crit_nested` | 144,027 | 140,027 | -2.8% |
| rv32 `crit_fields` | 110,065 | 96,065 | -12.7% |
| rv32 `isr_query` | 72,016 | 70,016 | -2.8% |
| rv32 `tick_count` | 60,015 | 28,018 | -53.3% |
| rv32 `switch_coop` | 176,052 | 172,052 | -2.3% |
| rv32 `switch_discard` | 280,018 | 182,019 | -35.0% |
| rv32 `switch_trap` / `switch_trap_self` | 516,017 / 248,032 | 512,017 / 178,032 | -0.8% / -28.2% |
| rv32 `new_ctx` / `new_ctx_trap` | 164,015 / 164,015 | 82,015 / 82,014 | -50.0% |
| rv32 `sim_isr` | 101,027 | 67,027 | -33.7% |
| M3, M4F `crit_on` / `crit_off` | 90,018 / 88,018 | 60,020 / 56,020 | -33.3% / -36.4% |
| M3, M4F `crit_nested` | 266,011 | 158,013 | -40.6% |
| M3, M4F `mask_on` / `mask_off` | 60,018 / 56,018 | 36,018 / 28,018 | -40.0% / -50.0% |
| M3, M4F `init_stack` | 82,013 | 68,013 | -17.1% |
| M3, M4F `sleep_decline` | 42,010 | 40,010 | -4.8%, from a fix |
| M3 `switch` / `_self` / `_fresh` | 212,026 / 106,014 / 284,020 | 176,026 / 88,014 / 234,020 | -17.0% / -17.0% / -17.6% |
| M4F `switch` / `_self` / `_fresh` | 212,026 / 106,014 / 284,020 | 196,026 / 98,014 / 254,020 | -7.5% / -7.5% / -10.6%, and it now saves the FPU |
| Xtensa `enter` / `exit` / `section` (static) | 24 / 29 / 107 | 9 / 14 / 44 | -62% / -52% / -59% |
| Xtensa `isr_mask` (static) | 6 | 9 | +3: it did not mask before |

Unmoved: rv32 `mask_on` 44,030, `mask_off` 40,030, `sim_crit` 62,277,
`sim_nested` 60,277, `sim_unwind` 60,036, `sim_tick` 36,026; M3 and M4F
`tick_count` 26,192, `isr_query` 28,017; Xtensa `in_isr` 8, `new_ctx` 33,
`tick` 16, `yield` 19, `yield_from_isr` 20.

| vein | wins |
|---|---|
| RISC-V critical section | `32c735e` `45d9519` |
| RISC-V switch and first context | `1cac995` `d1af21e` `ec39ca0` |
| Cortex-M masks and critical section | `ffa73fe` `680b718` `865b8b1` |
| Cortex-M `PendSV` and first frame | `3a1450f` `bf53ee1` `dee1d7c` `ce6ac50` |
| Xtensa critical section | `419cf03` `420023f` |
| one each, so not veins | sim ISR mask `0e77bce`; RISC-V counters `082da3e` |

**Refuted, each measured and put back.**

| idea | result |
|---|---|
| rv32: write `MIE` back untested in the ISR half too | `mask_on` -2,001, `mask_off` +1,999, and handlers are the `off` case |
| rv32: plain load/add/store for a counter while masked | `exits`: `crit_on` 62,040 -> 64,040; `nesting`: `crit_nested` 140,027 -> 154,027. One `amoadd` is one instruction. The same change WON on Cortex-M and Xtensa, where an atomic add is a retry loop |
| rv32: the first context as a literal with plain zeros | `new_ctx` 164,015 -> 170,015: a longer run of zeros, still a `memset` |
| Cortex-M: `#[inline]` on `init_stack` | `init_stack` 68,013 -> 46,018, `switch_fresh` 234,020 -> 252,024 |
| Cortex-M: `#[inline]` on `pend_switch`; the counters on Cortex-M and Xtensa | 0, or 11 in 26,192: in line already |
| Xtensa: compare the nesting count as loaded | `exit` 19 -> 21: this core has `maxu`. It won on the other two |
| sim: the guarded exit the x86 build uses | `sim_crit` -4,000, `sim_nested` +2,000, `sim_isr` +2,000 |

**What the fixes cost.** The RISC-V compiler barrier (`a10bc53`): one
instruction a nested section and one an ISR query. RISC-V `in_isr` (`69351e8`):
one. The FPU save (`cdda90a`): twelve a switch on M4F, of which `bf53ee1` took
seven back for a task with no FPU state. The Xtensa mask (`045907b`): three,
static. The yield count, tickless phase, radio adapter and two host-port fixes
have no row that went up.

**Not known.** The Xtensa numbers count emitted code, all arms; nothing here
runs an LX7 and none of it was tried on a chip. The flash cost of putting the
pairs in line on Cortex-M and Xtensa was not measured (`small` keeps the old
shape). The README's 74 for a preemptive RV32 switch was counted by a tool in
the umbrella and not taken again; the switch itself is one shorter. The RISC-V
port saves no float registers. An instruction count is not a time.

Method: rows are 2,000 rounds unless the bench says otherwise, inputs behind
`black_box`. rv32: `bench/rv32-ir`, rv32imac, -O2, no LTO, QEMU `virt`,
`-icount shift=0`, `minstret`. Cortex-M: `bench/m3-ir`, -O2, QEMU `mps2-an385`
and `mps2-an386`, a 25 MHz board timer under `-icount shift=10`. Xtensa:
`bench/xtensa-static`, `objdump` of the library. Same source, same number.
rustc 1.100.1. Gate at the end: 44 tests pass, 2 ignored; clippy and fmt clean;
nine cells pass (five Cortex-M, two of them only with the local
`rusty_rtos_core` patch, and four RV32) and `firmware/host-kernel`; the port
crates check on `thumbv7em-none-eabihf` and `riscv32imac-unknown-none-elf`.

## The sim port against the C Posix port (2026-09-09, K1)

| gate | result | method |
|---|---|---|
| sim contract v1 implemented identically on both sides | yes | `kairos conform --all --ticks 100000` from the umbrella: 8,408,764 trace lines identical across nine scenarios, and the counters with them. A port that delivered a tick one critical-section exit early or late would move every line after it, so the trace is the proof |
| the tail of a switched-out call is tallied, not counted | yes | `Port::begin_unwind` / `end_unwind`: a thread stops at the switch, a stackless call does not, so the abandoned frame's exits are charged to the task when it next runs. Counting them rather than discarding them is what `blocktim` needed — a tail can open a section of its own, and `xQueueReceive`'s timeout path does |
| `ulKairosExits` at 100,000 ticks | 1,066,689 on both sides | the harness's `KAIROS_RESULT` line; on the C side from the patched `port.c`, here from `SimPort` |
| `ulKairosYields` at 100,000 ticks | 179,588 on both sides | as above |
| `unsafe` blocks in this package | 0 | `UNSAFE.md`; `forbid(unsafe_code)` in both crates. The silicon ports, which will have some, are K3 |

## The build fact (2026-09-09)

| gate | result | method |
|---|---|---|
| `cargo test --workspace` | 6 tests pass | the sim port's own: exits are not counted before the scheduler runs, every sixteenth outermost exit raises a tick, nested sections count once, the tick entry does not recurse into the counter, a raised tick is taken once, yields are counted and taken once |
| `cargo check -p rusty_rtos_port-core --no-default-features` and `--features alloc` on `thumbv7em-none-eabihf`, `thumbv8m.main-none-eabihf`, `riscv32imac-unknown-none-elf`, `riscv32imafc-unknown-none-elf` | all 8 rungs pass | `kairos check rusty_rtos_port --fmt --clippy --test --deny`, exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean | same run |
| `cargo deny check` | advisories ok, bans ok, licenses ok, sources ok | same run |
| Miri | green | `cargo +nightly miri test --lib`, miri 0.1.0 of 2026-09-08 |

No speed number, no size number, no chip. A port's numbers are cycle counts
at a context switch, and this package has no context switch yet — that is
K3, with the first silicon.

## The host port: a task gets a real stack from the OS (2026-09-11, K6)

`rusty_rtos_port-host` runs one OS thread per task with a single run
permit, the shape FreeRTOS's own Posix and MSVC-MinGW ports use. It exists
because the Kairos kernel is stackless — a blocking call answers
`Wait::Blocked`, meaning "call again when this task next runs" — and a task
written in **C** cannot work that way: `vTaskDelay` must return *later*,
with its locals intact, and locals in C live on a stack.

Until this crate there was nowhere on a host to put one. That is why K6's
kill test ran on QEMU Cortex-M3 before it ran on a laptop, in the opposite
order to the one the plan gives.

### The claim, and the measurement that carries it

`firmware/host-kernel` is the M3 scheduling cell's experiment, moved off the
chip: same kernel, same fixed-priority preemptive scheduler, same
assertions. Its low-priority task **never blocks and never yields** — the
shape of `integer.c` and `flop.c`, which with `configUSE_PREEMPTION` set
rely on being taken off the CPU — so the high task's lap count can only come
out if the port preempts.

| | switches | high-task laps | verdict |
|---|---:|---:|---|
| preemption on | 841 | 40 of an expected 40 | PASS, 8 checks |
| `KAIROS_HOST_NO_PREEMPT=1` | — | **1** of an expected 120 | FAIL, 3 checks |

Method: `cargo run --release`, 400 ticks at 1 kHz, `DELAY_TICKS = 10`. The
poison row is the same binary with preemption declined at runtime, which is
also what the platforms without a backend look like.

### What this cell asserts that the M3 cell could not

**Exactly one task is on the CPU at a time.** On a chip that is free; here
every task is a real OS thread the operating system would happily run in
parallel, so the single run permit is doing real work and a bug in it is a
data race rather than a wrong number. Each task stamps its index on entry
and checks it, and the run reports zero overlaps.

### Why freezing a thread is safe here, and where the argument stops

Suspending an arbitrary thread is a famous way to deadlock. It is safe in
[`Ticker::interrupt`] because of the ORDER: the tick thread takes the
critical-section lock FIRST, and every kernel call and every heap call is
inside that lock, so a thread that is not holding it is not holding a lock
of ours.

What that does not cover is a lock we do not own — the C runtime's
allocator, or `stdout`. The demo files touch neither; a cell that prints
from a task must do it inside `enter_critical`, and this one does.

### Three defects, all of them about the difference from a chip

1. **A voluntary handover could interleave with the tick thread's.** A task
   asked the scheduler, the tick thread froze it mid-answer and handed the
   CPU elsewhere, and the thawed task later completed a handover whose
   answer was stale — granting the permit to a task that should not have
   it. The decision and the handover now happen with the tick locked out.
2. **`pend_switch` took a switch where `PendSV` only PENDS one.** On a chip
   `portYIELD()` writes PENDSVSET and returns; the switch happens when
   every kernel call has finished. Taking it immediately re-entered the
   kernel while an outer call still held a `&mut` to it.
3. **The tick thread asked the scheduler when it could not act on the
   answer.** `switch_context` MOVES the kernel's current task; asking and
   then declining to switch left the kernel and the port disagreeing about
   who was running, so every API meaning "the calling task" named the wrong
   one.

### The Unix backend: a thread that freezes ITSELF (2026-09-11)

Preemption needs a way to stop a thread where it stands. Windows hands one
over — `SuspendThread` stops another thread from outside — and **Unix has
no such call at all**. What it has is a signal, and a signal handler is the
only code that runs in another thread's context without that thread's
cooperation. So on Unix the tick thread sends `SIGUSR1` and the target
parks *itself* in `sigsuspend` until `SIGUSR2` arrives. It is the shape
FreeRTOS's own `portable/ThirdParty/GCC/Posix` port uses.

Measured on Linux (WSL2, Ubuntu, glibc), `firmware/host-kernel`, the same
cell and the same assertions as the Windows row above:

| | switches | "could not freeze" | high-task laps | verdict |
|---|---:|---:|---:|---|
| preemption on | 400 of 400 wanted | **0** | 40 of an expected 40 | **PASS, 11 checks** |
| `KAIROS_HOST_NO_PREEMPT=1` | — | — | **1** | **FAIL, 5 checks** |

The poison row is the point. A preemption test that only ever passes is not
evidence, because it might be passing for some other reason; the same
binary with the mechanism declined at runtime has to fail, and it fails on
exactly the checks that depend on it — including "the SECOND task at the
low task's priority ran at all", which goes from 4,734,144 laps to **zero**.

#### Two races, and both are in the handoff rather than the signal

**`pthread_kill` returns when the signal is QUEUED, not when it is
handled.** If `freeze` answered there, the tick thread would grant the CPU
to a new task while the old one was still running on it — two tasks live at
once, which is the one thing a single run permit exists to prevent. So
`freeze` waits until it can observe the target parked and answers `false`
if it never does, in which case the caller declines the switch instead of
taking it unsafely. That is why the table's "could not freeze" column
exists and why its value being 0 is worth printing.

**The lost wakeup.** The handler marks itself parked and then calls
`sigsuspend`; a thaw landing between those two would be delivered to a
thread that is not yet waiting, and the thread would sleep for ever on a
wake-up that already happened. `SIGUSR2` is therefore in the suspend
handler's `sa_mask`, so it is blocked for the whole handler: a thaw in that
gap stays *pending*, and `sigsuspend` atomically unblocks it, which
delivers it immediately and returns. The handler still re-checks the state
in a loop rather than trusting the wake-up.

Nothing inside the handler allocates, locks, or touches a thread-local — a
Rust thread-local can allocate on first touch, which is not safe in a
signal handler. It reads `pthread_self`, scans a fixed static table of
atomics, and calls `sigsuspend`. All of those are async-signal-safe.

`PREEMPTIVE` is now `true` on Windows and on Unix, and `false` on a
platform that is neither — reported rather than assumed, so a cell can
still refuse to call a starved demo a pass.

### A port must say that it commits the switch

`Port::COMMITS_SWITCH` tells the kernel whether the port takes the context
switch itself. Every bare-metal port in this package declares it `true`.
`HostPort` did not, and the default is `false` — so the kernel treated
itself as STACKLESS, moved `current` inside `port_yield` by calling
`switch_context` directly, and the port then switched AGAIN on the way out.

**Two selections per yield.** The round robin advanced twice, and on a
ready list of two that is the same task every time, for ever.

The cell that found it is this package's own:

| `firmware/host-kernel`, two never-yielding tasks at ONE priority | laps |
|---|---|
| before | 13,489,456 against **0** |
| after | 6,077,079 against 6,065,221 |

It matters well beyond this package. In `rusty_rtos-capi`'s host cell it was
what stopped `EventGroups` and `dynamic` dead under sustained checking,
because their tasks sit at the same priority as a busier demo's — per-task
turns showed `QProdB2` (priority 0) on 107,299 against `SetB` (priority 0)
on **124**. With the constant declared, that cell went from 19 of 21 to
**21 of 21**.

The trait's doc also names the other half of the cost, and it is the same
sentence that describes a bug already worked around elsewhere: "Between the
two, code runs as a task the kernel no longer thinks is current — and a
blocking call made in that gap parks the wrong task." That was the identity
divergence `GenQTest` found, patched at the time with a `reconcile()`
function in the C ABI host cell. With the port declaring itself properly
there is nothing to reconcile, and `reconcile()` was deleted rather than
left standing beside its own fix.

**Three refutations came first**, and they are worth as much as the fix:
arena exhaustion (heap free constant at 7,584 all run), a global stall
(62k/64k/63k switches per period — the system was never slow), and
`integer.c` hogging the CPU (removing it changed nothing). The list
primitive and the kernel were both exonerated by tests that are now in the
tree: 4 in `rusty_rtos_core` including rotation across other lists being
emptied and refilled, 2 in `rusty_rtos_kernel-core`.

`grants_to`, `tick_stats`, `thread_of`, `orphaned_threads`,
`switch_pending`, `critical_depth` and `my_index` were added for this hunt
and stayed. A port that cannot say who it gave the CPU to cannot be
debugged from outside.

| gate | result |
|---|---|
| `cargo test -p rusty_rtos_port-host` | 6 tests pass |
| `cargo run --release` in `firmware/host-kernel` | passes, 8 checks including equal-priority fairness |
| `unsafe` blocks | 4, all `SuspendThread` / `ResumeThread` / `DuplicateHandle` / `CloseHandle`, each fenced with `#[expect(unsafe_code)]` |
