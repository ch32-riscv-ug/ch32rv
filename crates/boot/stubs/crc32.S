# crc32: the CRC-32 (IEEE, as zlib's crc32) of each of `pages` blocks of `bytes` bytes from `addr`,
# so the host can tell which pages of flash already hold the image without reading them back
# (one exchange for several pages instead of one per 64 bytes). Word at a time: a little-endian
# word XORed in and 32 bit steps is the same as 4 bytes in order. Runs from the rv003usb
# bootloader's scratchpad: a0 = the report (ID word first), args after this code: [addr (4-byte
# aligned), bytes (a multiple of 4, > 0), pages (> 0)]. The CRCs go over the args, one word per
# page, from the args on. Ends by writing -1 to 0(a0). See crates/boot/src/lib.rs (CRC32).
#
# Registers: a0-a5, s0, s1 and t1 only, and it returns through t1 with ra as saved on entry
# (ra itself may come back from an interrupt changed) - rv003usb's USB interrupt
# (7f78d7b) does not give the others back: on a CH32V00x its 1 ms SE0 keepalive leaves through
# `auipc t0 / c.jr t0` with t0 never saved, and it saves t2 / ra only once a packet's preamble is
# through but restores them also when it gives up before that, from slots an earlier interrupt
# left. A loop that kept the polynomial in t0 gave a different CRC for the first page every time
# and a wrong one for the rest on a CH32V006.
	addi	sp, sp, -16
	sw	s0, 0(sp)
	sw	s1, 4(sp)
	sw	ra, 8(sp)
	addi	a4, a0, %lo(args+4)	# a4 = args, then where the next CRC goes
	lw	a1, 0(a4)		# a1 = address
	lw	a2, 4(a4)
	sw	a2, 12(sp)		# bytes per page, on the stack
	lw	a3, 8(a4)		# a3 = pages
	li	s0, 0xedb88320		# the reflected polynomial
1:
	li	a5, -1			# crc
	lw	a2, 12(sp)
	add	a2, a2, a1		# a2 = end of this page
2:
	lw	t1, 0(a1)
	xor	a5, a5, t1
	li	s1, 32
3:
	andi	t1, a5, 1
	neg	t1, t1
	and	t1, t1, s0
	srli	a5, a5, 1
	xor	a5, a5, t1
	addi	s1, s1, -1
	bnez	s1, 3b
	addi	a1, a1, 4
	bne	a1, a2, 2b
	not	a5, a5
	sw	a5, 0(a4)
	addi	a4, a4, 4
	addi	a3, a3, -1
	bnez	a3, 1b
	lw	s0, 0(sp)
	lw	s1, 4(sp)
	lw	t1, 8(sp)		# where to return
	addi	sp, sp, 16
	li	a3, -1
	sw	a3, 0(a0)		# done
	jr	t1
.balign 4
args:
