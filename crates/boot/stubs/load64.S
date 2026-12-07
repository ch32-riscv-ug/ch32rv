# load64: put 64 bytes into the FLASH page buffer (fast page programming). After each word's
# BUF_LOAD it reads that flash address, which stalls until the load is done - as rv003usb /
# minichlink's write_block does; polling FLASH_STATR.BSY there instead never ended on a CH32V003
# behind its bootloader. Runs from the rv003usb bootloader's scratchpad: a0 = the report (ID word
# first), args after this code: [dest address, FLASH_STATR], then the 64 data bytes. FLASH_CTLR
# must already be PAGE_PG with the buffer reset. Ends by writing -1 to 0(a0). See
# crates/boot/src/lib.rs (LOAD64) for how it is assembled.
	addi	a4, a0, %lo(args+4)	# a4 = args
	c.lw	a1, 0(a4)		# a1 = destination
	c.lw	a5, 4(a4)		# a5 = FLASH_STATR (0x4002200C); CTLR at +4
	addi	a2, a1, 64		# a2 = end
1:
	c.lw	a3, 8(a4)		# data word
	c.sw	a3, 0(a1)		# into the page buffer at its flash address
	lui	a3, %hi(0x00050000)	# CTLR = PAGE_PG | BUF_LOAD
	c.sw	a3, 4(a5)
	c.lw	a3, 0(a1)		# read it back: stalls until the load is done
	c.addi	a1, 4
	c.addi	a4, 4
	blt	a1, a2, 1b
	c.li	a3, -1
	c.sw	a3, 0(a0)		# done
	ret
.balign 4
args:
