//! en: The CH32H417's core 1 (V5F) for `gdb --core 1`. The probe's own ops are core 0's, so core 1
//! goes over raw DMI (hartsel 1). It sleeps after a reset until core 0 writes its start address
//! (PFIC WAKEIP1) and sets an event; a halt request to it before that leaves the debug pins
//! unanswered until the power is cut, so none is ever sent to a core 1 that has not been woken.
//! ja: `gdb --core 1` のための CH32H417 の core 1(V5F)。probe の op は core 0 用なので、生の DMI
//! (hartsel 1)で扱う。core 1 は reset の後、core 0 が開始番地(PFIC の WAKEIP1)を書いて event を
//! 立てるまで眠っている。その間に haltreq を送ると電源を切るまでデバッグの端子が応えないので、
//! 起きていない core 1 には決して送らない。

use std::time::{Duration, Instant};

use ch32rv_dmi::{DebugModule, DmiError, DmiOp, DtmAccess, RegName, ResetMode, TargetAccess};
use ch32rv_oep::target::OepDtm;

const DMCONTROL: u8 = 0x10;
const DMSTATUS: u8 = 0x11;
const HALTREQ: u32 = 1 << 31;
const ALL_HALTED: u32 = 1 << 9;
const ALL_RUNNING: u32 = 1 << 11;

/// PFIC WAKEIP1: where core 1 starts when it is woken (bits 31:10).
const WAKEIP1: u32 = 0xE000_E724;
/// en: A 1 KB aligned word of the shared SRAM (0x20100000, 512 KB) core 1 is made to start at; its
/// content is put back. ja: core 1 をいったん始めさせる共有 SRAM の番地。中身は戻す。
const STUB: u32 = 0x2013_FC00;
/// en: What it runs there: say so in the word after the code, then loop.
/// ja: そこで走る命令。後ろの語に印を書いて、回り続ける。
const STUB_CODE: [u32; 4] = [
    0x0000_0297, // auipc t0, 0
    0x0052_a623, // sw    t0, 12(t0)
    0x0000_006f, // j     .
    0,           // the mark
];
/// How long core 0's startup may take before it wakes core 1.
const WAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// en: Core 0 while core 1 may be asleep: a debug module that takes it for the only hart. DMSTATUS
/// says "running" of a sleeping core 1 (0x004f0c82, LinkE, 2026-12-29), so the usual halting of
/// the other harts around a register access would send it the halt request it must not get.
/// ja: core 1 が眠っているかもしれない間の core 0。hart が 1 つだけの DM として扱う。眠っている
/// core 1 も DMSTATUS では running に見えるので、ほかの hart を止める普段の処理が haltreq を送ってしまう。
struct Core0<'a, 'b>(&'a mut OepDtm<'b>);

impl DtmAccess for Core0<'_, '_> {
    fn hart_count(&self) -> Option<u32> {
        Some(1)
    }
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
        if addr == DMSTATUS {
            let v = self
                .0
                .dmi_sequence(&[DmiOp::Write(DMCONTROL, 1), DmiOp::Read(DMSTATUS)])?;
            return v.first().copied().ok_or(DmiError::Timeout);
        }
        self.0.dmi_read(addr)
    }
    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
        self.0.dmi_write(addr, value)
    }
    fn dmi_nop(&mut self) -> Result<(), DmiError> {
        Ok(())
    }
    fn dmi_sequence(&mut self, ops: &[DmiOp]) -> Result<Vec<u32>, DmiError> {
        self.0.dmi_sequence(ops)
    }
}

pub(crate) struct Core1<'a, 'b> {
    t: &'a mut OepDtm<'b>,
    /// The hart the last DMCONTROL write selected.
    selected: u32,
}

impl<'a, 'b> Core1<'a, 'b> {
    pub(crate) fn new(t: &'a mut OepDtm<'b>) -> Self {
        Core1 { t, selected: 1 }
    }

    pub(crate) fn probe(&mut self) -> &mut OepDtm<'b> {
        self.t
    }

    fn status(&mut self, hart: u32) -> Result<u32, DmiError> {
        let v = self.t.dmi_sequence(&[
            DmiOp::Write(DMCONTROL, 1 | (hart << 16)),
            DmiOp::Read(DMSTATUS),
        ])?;
        v.first().copied().ok_or(DmiError::Timeout)
    }

    /// Core 1 has been woken: it runs, or it is halted somewhere in its program.
    pub(crate) fn awake(&mut self) -> Result<bool, DmiError> {
        let s = self.status(1)?;
        if s & ALL_RUNNING != 0 {
            return Ok(true);
        }
        if s & ALL_HALTED == 0 {
            return Ok(false);
        }
        // Halted out of a reset (a WCH-LinkE's AttachChip does it): pc 0, core 0's code.
        Ok(DebugModule::new(self).read_reg(RegName::Pc)? != 0)
    }
}

impl DtmAccess for Core1<'_, '_> {
    fn selected_hart(&self) -> u32 {
        1
    }
    fn hart_count(&self) -> Option<u32> {
        Some(2)
    }
    /// DMSTATUS is the selected hart's, and the selection may have gone back to 0 between two
    /// requests (the probe's or another client's own DMI): it is made again in the same request.
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiError> {
        if addr == DMSTATUS {
            return self.status(self.selected);
        }
        self.t.dmi_read(addr)
    }
    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiError> {
        if addr == DMCONTROL {
            self.selected = (value >> 16) & 0x3ff;
            if value & HALTREQ != 0
                && self.selected == 1
                && self.status(1)? & (ALL_RUNNING | ALL_HALTED) == 0
            {
                return Err(DmiError::OperationFailed(
                    "core 1 (V5F) sleeps: core 0 has not woken it since the reset".to_owned(),
                ));
            }
        }
        self.t.dmi_write(addr, value)
    }
    fn dmi_nop(&mut self) -> Result<(), DmiError> {
        Ok(())
    }
    fn dmi_sequence(&mut self, ops: &[DmiOp]) -> Result<Vec<u32>, DmiError> {
        self.t.dmi_sequence(ops)
    }
}

/// en: Reset the part and hold core 1 at the first instruction of its program: core 0 runs up to
/// its write of WAKEIP1 (a store trigger), the address there is swapped for a one-instruction loop
/// in RAM, and core 1, woken into the loop, is halted there and given its real start address. Core
/// 0 goes on as it would. Returns that address.
/// ja: reset して、core 1 をそのプログラムの最初の命令で止める。core 0 を WAKEIP1 への書き込みまで
/// 走らせ(store の trigger)、番地を RAM の 1 命令の loop に差し替え、そこで起きた core 1 を止めて、
/// 本来の開始番地を pc に入れる。core 0 はそのまま進む。
pub(crate) fn hold_core1_at_start(t: &mut OepDtm<'_>) -> Result<u32, String> {
    let e = |what: &'static str| move |e: DmiError| format!("{what}: {e}");
    t.reset(ResetMode::HaltAtReset).map_err(e("reset"))?;
    let mut c0 = Core0(t);
    let mut dm = DebugModule::new(&mut c0);
    if !dm
        .set_store_trigger(0, WAKEIP1)
        .map_err(e("store trigger on core 0"))?
    {
        let _ = dm.resume();
        return Err("core 0 takes no store trigger".to_owned());
    }
    dm.resume().map_err(e("run core 0"))?;
    let woke = wait(WAKE_TIMEOUT, || dm.is_halted()).map_err(e("core 0"))?;
    if !woke {
        dm.halt().map_err(e("halt core 0"))?;
    }
    dm.clear_hw_breakpoint(0).map_err(e("clear the trigger"))?;
    if !woke {
        let _ = dm.resume();
        return Err(format!(
            "core 0 (V3F) did not start core 1 (V5F) within {} s of the reset: the program in \
             flash may run on core 0 alone (CPU Core: V3F) - debug it without --core 1",
            WAKE_TIMEOUT.as_secs()
        ));
    }
    // en: The trigger stops before the store, and WAKEIP1 does not read back what was written:
    // the address is the store's source register. ja: trigger は store の前で止まる。WAKEIP1 は
    // 書いた値を読めないので、store の元の register から取る。
    let pc = dm.read_reg(RegName::Pc).map_err(e("core 0's pc"))?;
    let code = dm.read_mem(pc, 4).map_err(e("read the store"))?;
    let insn = code
        .as_chunks::<4>()
        .0
        .first()
        .map_or(0, |b| u32::from_le_bytes(*b));
    let Some(source) = store_source(insn) else {
        let _ = dm.resume();
        return Err(format!(
            "core 0 stopped at 0x{pc:08x} at no store ({insn:08x})"
        ));
    };
    let start = dm
        .read_reg(RegName::Gpr(source))
        .map_err(e("read the start address"))?
        & !0x3ff;
    dm.step().map_err(e("step core 0"))?;
    let kept = dm.read_mem(STUB, 16).map_err(e("read RAM"))?;
    let code: Vec<u8> = STUB_CODE.iter().flat_map(|w| w.to_le_bytes()).collect();
    dm.write_mem(STUB, &code)
        .and_then(|()| dm.write_mem(WAKEIP1, &STUB.to_le_bytes()))
        .map_err(e("write the start address"))?;
    dm.resume().map_err(e("run core 0"))?;
    // en: The mark is read through core 0, stopped for it a moment.
    // ja: 印は core 0 を一瞬止めて読む。
    let up = wait(Duration::from_secs(1), || {
        std::thread::sleep(Duration::from_millis(2));
        dm.halt()?;
        let mark = dm.read_mem32(STUB + 12)?;
        dm.resume()?;
        Ok(mark != 0)
    })
    .map_err(e("core 1"))?;
    drop(dm);
    if !up {
        return Err("core 1 (V5F) did not start".to_owned());
    }
    let mut c1 = Core1::new(t);
    let mut dm = DebugModule::new(&mut c1);
    dm.halt().map_err(e("halt core 1"))?;
    dm.write_reg(RegName::Pc, start)
        .and_then(|()| dm.write_mem(STUB, &kept))
        .map_err(e("set core 1's pc"))?;
    Ok(start)
}

/// The register a 32-bit store writes (`sw`, `c.sw`), or None when `insn` is neither.
fn store_source(insn: u32) -> Option<u8> {
    if insn & 0x707f == 0x2023 {
        return Some(((insn >> 20) & 31) as u8);
    }
    (insn & 0xe003 == 0xc000).then_some(((insn >> 2) & 7) as u8 + 8)
}

fn wait(
    limit: Duration,
    mut done: impl FnMut() -> Result<bool, DmiError>,
) -> Result<bool, DmiError> {
    let end = Instant::now() + limit;
    loop {
        if done()? {
            return Ok(true);
        }
        if Instant::now() >= end {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_store_names_its_source() {
        assert_eq!(store_source(0x0053_2023), Some(5)); // sw t0, 0(t1)
        assert_eq!(store_source(0x72a7_a223), Some(10)); // sw a0, 1828(a5)
        assert_eq!(store_source(0x1234_c398), Some(14)); // c.sw a4, 0(a5)
        assert_eq!(store_source(0x0005_2283), None); // lw t0, 0(a0)
    }
}
