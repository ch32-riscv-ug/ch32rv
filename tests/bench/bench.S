# en: The program every bench case runs: base ISA, 16 registers, no RAM, no peripheral, so one image
#     runs on every CH32 RISC-V part. s0 counts the rounds; a0 never changes.
# ja: 全ケースが使うプログラム。RAM も周辺も使わず、1 つの image がどの CH32(RISC-V)でも走る。
#     s0 が周回数、a0 は変わらない。
    .option norvc
    .globl _start, tick
_start:
    li   a0, 0x12345678
    li   s0, 0
again:
    addi s0, s0, 1
    jal  ra, tick
    j    again
tick:
    addi a1, s0, 0
    nop
    ret
