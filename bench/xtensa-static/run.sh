#!/bin/sh
# Static Xtensa (LX7) instruction counts. Needs the `esp` toolchain.
#   ./run.sh        ROW lines      ./run.sh asm    the disassembly as well
set -u
cd "$(dirname "$0")" || exit 1
P() { cygpath -m "$1" 2>/dev/null || echo "$1"; }
REL=${CARGO_TARGET_DIR:-target}/xtensa-esp32s3-none-elf/release
rm -f "$REL"/libxtensa_static.rlib "$REL"/deps/librusty_rtos_port_xtensa-*.rlib
cargo +esp build --release -q || { echo "BUILD FAILED"; exit 1; }
[ -f "$REL/libxtensa_static.rlib" ] || { echo "NO LIBRARY in $REL"; exit 1; }
for f in "${RUSTUP_HOME:-$HOME/.rustup}"/toolchains/esp/xtensa-esp-elf/bin/xtensa-esp32s3-elf-objdump*; do OD=$f; done
DIS=$REL/xtensa-static.dis
: > "$DIS"
for f in "$REL"/libxtensa_static.rlib "$REL"/deps/librusty_rtos_port_xtensa-*.rlib; do
  "$OD" -dr --no-show-raw-insn "$(P "$f")" >> "$DIS" || exit 1
done
[ "${1:-}" = asm ] && cat "$DIS"
python count.py "$(P "$DIS")"
