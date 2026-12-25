#!/bin/sh
# Exact Cortex-M instruction rows.   ./run.sh        Cortex-M3 (thumbv7m, an385)
#                                    ./run.sh m4f    Cortex-M4F (eabihf, an386)
# `-icount shift=10` makes every instruction 1,024 ns of virtual time, and the
# board's 25 MHz timer reads that back: 25.6 ticks an instruction, so a tick
# count names one instruction count. Exits non-zero on a failed build, a stale
# binary, or a run that did not reach RESULT: PASS.
set -u
cd "$(dirname "$0")" || exit 1
case "${1:-m3}" in
  m3)  T=thumbv7m-none-eabi;     M="-machine mps2-an385 -cpu cortex-m3" ;;
  m4f) T=thumbv7em-none-eabihf;  M="-machine mps2-an386 -cpu cortex-m4" ;;
  *) echo "m3 or m4f"; exit 2 ;;
esac
P() { cygpath -m "$1" 2>/dev/null || echo "$1"; }
BIN=${CARGO_TARGET_DIR:-target}/$T/release/m3-ir
rm -f "$BIN"
cargo build --release -q --target $T || { echo "BUILD FAILED"; exit 1; }
[ -f "$BIN" ] || { echo "NO BINARY at $BIN"; exit 1; }
OUT=$(timeout 50 qemu-system-arm $M -nographic -monitor none -icount shift=10,sleep=off \
  -semihosting-config enable=on,target=native -kernel "$(P "$BIN")" 2>/dev/null </dev/null)
echo "$OUT"; case "$OUT" in *"RESULT: PASS"*) ;; *) echo "RUN FAILED"; exit 1;; esac
