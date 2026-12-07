# start: program the loaded page buffer into the page at the given address (FLASH_ADDR, then
# CTLR = PAGE_PG | STRT) and return at once: the host waits for BSY (FLASH_STATR) itself - a stub
# that waited here kept the bootloader from answering the GET_REPORT that follows (EPIPE).
# args after this code: [page address, FLASH_STATR]. Ends by writing -1 to 0(a0). See load64.S.
	addi	a4, a0, %lo(args+4)
	c.lw	a1, 0(a4)		# a1 = page address
	c.lw	a5, 4(a4)		# a5 = FLASH_STATR; ADDR at +8, CTLR at +4
	c.sw	a1, 8(a5)		# FLASH_ADDR = page
	lui	a3, %hi(0x00010000)
	addi	a3, a3, 0x40		# CTLR = PAGE_PG | STRT
	c.sw	a3, 4(a5)
	c.li	a3, -1
	c.sw	a3, 0(a0)		# done
	ret
.balign 4
args:
