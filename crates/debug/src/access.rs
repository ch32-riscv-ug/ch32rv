//! en: Which memory an instruction reads or writes: a data trigger stops the hart right before the
//! access and does not say which trigger it was, so with several watchpoints set the instruction
//! at pc tells. RV32IMAFC and WCH's compressed byte / half-word forms (XWCHC).
//! ja: 命令がどのメモリを読み書きするか。データの trigger はアクセスの直前で止まり、どの trigger
//! だったかは分からないので、watchpoint が複数あるときは pc の命令から決める。

/// `size` bytes at `offset` from register `base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Access {
    pub base: u8,
    pub offset: i32,
    pub size: u32,
    pub load: bool,
    pub store: bool,
}

/// The access of the instruction at the start of `code`; None when it makes none.
pub(crate) fn access(code: &[u8]) -> Option<Access> {
    let half = u32::from(u16::from_le_bytes(code.get(..2)?.try_into().ok()?));
    if half & 3 == 3 {
        return full(u32::from_le_bytes(code.get(..4)?.try_into().ok()?));
    }
    // Bits `hi..=lo` of the instruction, placed at `at`.
    let f = |hi: u32, lo: u32, at: u32| ((half >> lo) & ((1 << (hi - lo + 1)) - 1)) << at;
    let near = 8 + f(9, 7, 0) as u8;
    let (base, offset, size, store) = match (half & 3, half >> 13) {
        // c.lw, c.flw / c.sw, c.fsw
        (0, k @ (2 | 3 | 6 | 7)) => (near, f(12, 10, 3) | f(6, 6, 2) | f(5, 5, 6), 4, k >= 6),
        // qk.c.lbu / qk.c.sb
        (0, k @ (1 | 5)) => (near, f(12, 12, 0) | f(11, 10, 3) | f(6, 5, 1), 1, k == 5),
        // qk.c.lbusp, sbsp, lhusp, shsp
        (0, 4) if half & (1 << 5) == 0 => (2, f(10, 7, 0), 1, half & (1 << 6) != 0),
        (0, 4) => (2, f(10, 8, 1) | f(7, 7, 4), 2, half & (1 << 6) != 0),
        // qk.c.lhu / qk.c.sh
        (2, k @ (1 | 5)) => (near, f(12, 10, 3) | f(6, 5, 1), 2, k == 5),
        // c.lwsp, c.flwsp / c.swsp, c.fswsp
        (2, 2 | 3) => (2, f(12, 12, 5) | f(6, 4, 2) | f(3, 2, 6), 4, false),
        (2, 6 | 7) => (2, f(12, 9, 2) | f(8, 7, 6), 4, true),
        _ => return None,
    };
    Some(Access {
        base,
        offset: offset as i32,
        size,
        load: !store,
        store,
    })
}

fn full(i: u32) -> Option<Access> {
    let base = ((i >> 15) & 31) as u8;
    let size = 1 << ((i >> 12) & 3);
    let signed = i as i32;
    let (offset, load, store) = match i & 0x7f {
        // load, load-fp
        0x03 | 0x07 => (signed >> 20, true, false),
        // store, store-fp
        0x23 | 0x27 => ((signed >> 25 << 5) | ((i >> 7) & 31) as i32, false, true),
        // lr, sc, amo
        0x2f => (0, i >> 27 != 3, i >> 27 != 2),
        _ => return None,
    };
    Some(Access {
        base,
        offset,
        size,
        load,
        store,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodings from clang (`rv32imac_xwchc` and `rv32if`).
    #[test]
    fn the_access_of_each_form() {
        let at = |code: &[u8]| access(code).map(|a| (a.base, a.offset, a.size, a.load, a.store));
        let half = |h: u16| at(&h.to_le_bytes());
        let word = |w: u32| at(&w.to_le_bytes());
        let (load, store) = (true, true);
        // sw a1,-0x800(gp); lw a1,-0x800(gp); sb a0,3(a2); lbu a4,1(a2)
        assert_eq!(word(0x80b1_a023), Some((3, -0x800, 4, false, store)));
        assert_eq!(word(0x8001_a583), Some((3, -0x800, 4, load, false)));
        assert_eq!(word(0x00a6_01a3), Some((12, 3, 1, false, store)));
        assert_eq!(word(0x0016_4703), Some((12, 1, 1, load, false)));
        // lr.w, sc.w, amoadd.w at (a1)
        assert_eq!(word(0x1005_a52f), Some((11, 0, 4, load, false)));
        assert_eq!(word(0x18c5_a52f), Some((11, 0, 4, false, store)));
        assert_eq!(word(0x00c5_a52f), Some((11, 0, 4, load, store)));
        // c.lw a0,4(a1); c.lw a0,64(a1); c.sw a0,8(a1); c.lwsp a0,4(sp); c.swsp a0,64(sp)
        assert_eq!(half(0x41c8), Some((11, 4, 4, load, false)));
        assert_eq!(half(0x41a8), Some((11, 64, 4, load, false)));
        assert_eq!(half(0xc588), Some((11, 8, 4, false, store)));
        assert_eq!(half(0x4512), Some((2, 4, 4, load, false)));
        assert_eq!(half(0xc0aa), Some((2, 64, 4, false, store)));
        // qk.c.lbu 1, 2, 16; sb 8; lhu 32; sh 2; lbusp 8; sbsp 1; lhusp 16; shsp 2
        assert_eq!(half(0x3188), Some((11, 1, 1, load, false)));
        assert_eq!(half(0x21a8), Some((11, 2, 1, load, false)));
        assert_eq!(half(0x2988), Some((11, 16, 1, load, false)));
        assert_eq!(half(0xa588), Some((11, 8, 1, false, store)));
        assert_eq!(half(0x318a), Some((11, 32, 2, load, false)));
        assert_eq!(half(0xa1aa), Some((11, 2, 2, false, store)));
        assert_eq!(half(0x8408), Some((2, 8, 1, load, false)));
        assert_eq!(half(0x80c8), Some((2, 1, 1, false, store)));
        assert_eq!(half(0x80a8), Some((2, 16, 2, load, false)));
        assert_eq!(half(0x8168), Some((2, 2, 2, false, store)));
        // addi, c.nop, c.addi, c.jr, nothing
        assert_eq!(word(0x0016_8693), None);
        assert_eq!(half(0x0001), None);
        assert_eq!(half(0x0505), None);
        assert_eq!(half(0x8082), None);
        assert_eq!(at(&[]), None);
    }
}
