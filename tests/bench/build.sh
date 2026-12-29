#!/bin/sh
# Rebuild bench.bin and its two ELFs (gdb refuses an ELF whose register count is not the hart's):
#   build.sh <directory with clang, ld.lld and llvm-objcopy>
set -eu
cd "$(dirname "$0")"
for abi in rv32e:ilp32e rv32i:ilp32; do
  "$1/clang" --target=riscv32-unknown-elf -march="${abi%:*}" -mabi="${abi#*:}" -nostdlib -fuse-ld=lld \
    -Wl,--image-base=0,-Ttext=0,--build-id=none,--no-relax -o "bench-${abi%:*}.elf" bench.S
  "$1/llvm-objcopy" -O binary "bench-${abi%:*}.elf" "bench-${abi%:*}.bin"
done
cmp bench-rv32e.bin bench-rv32i.bin
mv bench-rv32e.bin bench.bin
rm bench-rv32i.bin
