# load64: put 64 bytes into the FLASH page buffer (fast page programming). The data comes XORed
# with a mask word the host picks per chunk (the fewest USB stuff bits: rv003usb's software USB
# refuses a report full of 1-runs, such as 64 bytes of 0xFF or 0x7F), and is XORed back here.
# After each word's BUF_LOAD it reads that flash address, which stalls until the load is done -
# as rv003usb / minichlink's write_block does; polling FLASH_STATR.BSY there instead never ended
# on a CH32V003 behind its bootloader. Runs from the rv003usb bootloader's scratchpad: a0 = the
# report (ID word first), args after this code: [dest address (64-byte aligned), FLASH_STATR,
# mask], then the 64 data bytes. FLASH_CTLR must already be PAGE_PG with the buffer reset. Ends
# by writing -1 to 0(a0). See crates/boot/src/lib.rs (LOAD64) for how it is assembled.
	addi	a4, a0, %lo(args+4)	# a4 = args
	c.lw	a1, 0(a4)		# a1 = destination
	c.lw	a5, 4(a4)		# a5 = FLASH_STATR (0x4002200C); CTLR at +4
	c.lw	a2, 8(a4)		# a2 = mask
1:
	c.lw	a3, 12(a4)		# data word
	c.xor	a3, a2			# undo the mask
	c.sw	a3, 0(a1)		# into the page buffer at its flash address
	lui	a3, %hi(0x00050000)	# CTLR = PAGE_PG | BUF_LOAD
	c.sw	a3, 4(a5)
	c.lw	a3, 0(a1)		# read it back: stalls until the load is done
	c.addi	a1, 4
	c.addi	a4, 4
	andi	t1, a1, 63		# until the next 64-byte boundary
	bnez	t1, 1b
	c.li	a3, -1
	c.sw	a3, 0(a0)		# done
	ret
.balign 4
args:
