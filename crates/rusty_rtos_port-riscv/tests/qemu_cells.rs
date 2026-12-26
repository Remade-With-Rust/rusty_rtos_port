//! The RV32 cells under `firmware/`, as host tests.
//!
//! The harness is `rusty_rtos_port-cortex-m`'s `tests/qemu_cells.rs`, whose
//! header says why it launches QEMU itself, why every run has a deadline, and
//! why the cells run only with `KAIROS_QEMU_CELLS` set. It is copied, not
//! shared, because each crate is published with its own tests.

// A host test: an `expect` or a `panic` IS the failure report, and the
// arithmetic is on deadlines and counts this file controls.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set this to run the cells. See the module note.
const GATE: &str = "KAIROS_QEMU_CELLS";

/// The deadline covers the QEMU RUN only -- the build happens before it,
/// undeadlined -- and a healthy cell boots and finishes in three to four
/// seconds. Twenty is generous for that and four and a half times cheaper
/// than ninety when a mutant HANGS, which is the common case here: a port
/// that stops switching never reaches the semihosting exit, so nearly
/// every caught mutant is caught by this timeout rather than by a failed
/// assertion.
const DEADLINE: Duration = Duration::from_secs(20);

fn enabled() -> bool {
    std::env::var_os(GATE).is_some()
}

fn firmware(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("firmware")
        .join(name)
}

/// The value of `key = "..."` in a cargo config, first occurrence.
fn field(text: &str, key: &str) -> Option<String> {
    let at = text.find(key)?;
    let rest = &text[at + key.len()..];
    let open = rest.find('"')?;
    let rest = &rest[open + 1..];
    let close = rest.find('"')?;
    Some(rest[..close].to_owned())
}

/// Build the cell, then run its QEMU command as a direct child under a
/// deadline. Answers whether it passed, and what it said.
fn cell(name: &str) -> (bool, String) {
    let dir = firmware(name);
    assert!(dir.is_dir(), "no such cell: {}", dir.display());

    // A nested cargo inherits the outer one's build environment, and a
    // leaked target or RUSTFLAGS silently retargets the cell.
    let mut build = Command::new(env!("CARGO"));
    build
        .args(["build", "--release"])
        .current_dir(&dir)
        .env_remove("CARGO_BUILD_TARGET")
        // The ELF is looked for under the cell's own `target/`.
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS");
    let built = build.output().expect("cargo build");
    if !built.status.success() {
        return (false, String::from_utf8_lossy(&built.stderr).into_owned());
    }

    // The cell's own config is the single source of truth for both the
    // target triple and the QEMU command line.
    let cfg = std::fs::read_to_string(dir.join(".cargo").join("config.toml"))
        .expect("the cell has a .cargo/config.toml");
    let target = field(&cfg, "target = ").expect("a [build] target");
    let runner = field(&cfg, "runner = ").expect("a runner");

    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).expect("Cargo.toml");
    let bin = field(&manifest, "name = ").expect("a package name");

    let elf = dir.join("target").join(&target).join("release").join(&bin);
    assert!(elf.is_file(), "no ELF at {}", elf.display());

    let mut parts = runner.split_whitespace();
    let program = parts.next().expect("a runner program");
    let log = std::env::temp_dir().join(format!("kairos-cell-{name}.log"));
    let sink = std::fs::File::create(&log).expect("a log file");
    let errs = sink.try_clone().expect("a second handle");

    let mut child = Command::new(program)
        .args(parts)
        .arg(&elf)
        .stdout(Stdio::from(sink))
        .stderr(Stdio::from(errs))
        .spawn()
        .unwrap_or_else(|e| panic!("{program} did not start: {e}"));

    let start = Instant::now();
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break Some(status),
            None if start.elapsed() >= DEADLINE => {
                // A port that stops switching never reaches the exit.
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let text = std::fs::read_to_string(&log).unwrap_or_default();
    match status {
        Some(s) => (s.success() && text.contains("RESULT: PASS"), text),
        None => (
            false,
            format!("TIMED OUT after {DEADLINE:?} -- the cell never exited\n{text}"),
        ),
    }
}

fn require(name: &str) {
    if !enabled() {
        return;
    }
    let (ok, text) = cell(name);
    assert!(ok, "{name} did not pass:\n{}", tail(&text));
}

/// The last few lines, which is where a cell puts its verdict.
fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(14);
    lines[from..].join("\n")
}

/// Ordinary memory read inside a critical section is read there, not hoisted
/// out of it.
#[test]
fn riscv_critical_cell_passes() {
    require("riscv32-qemu-critical");
}

/// The cooperative switch.
#[test]
fn riscv_switch_cell_passes() {
    require("riscv32-qemu-switch");
}

/// The radio adapter's task bookkeeping, which builds only for a chip.
#[test]
fn riscv_radio_adapter_cell_passes() {
    require("riscv32-qemu-radio-adapter");
}

/// The preemptive switch, taken in the trap.
#[test]
fn riscv_preempt_cell_passes() {
    require("riscv32-qemu-preempt");
}
